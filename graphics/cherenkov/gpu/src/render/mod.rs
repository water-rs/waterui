//! The render thread: sole owner of GPU state.

use cherenkov::FrameRate;
use cherenkov::wgsl::content_module;
use waterui_frame_rate::combine_all;

mod bindings;
mod bitmap;
mod capabilities;
mod colr;
mod composite;
#[cfg(all(test, unix, not(target_vendor = "apple")))]
pub use composite::vulkan::TestOverride as VulkanTileOverride;
pub mod composition;
mod content_range;
mod damage;
pub mod damage_debug;
pub mod diag;
#[cfg(target_os = "linux")]
pub mod dmabuf_export;
pub mod external;
pub mod filter;
mod glyph;
mod gpu_content;
mod gpu_cov;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
mod headroom;
mod image_storage;
mod instance;
mod lower;
#[cfg(target_vendor = "apple")]
mod metal_fast;
mod paint;
mod path;
mod repaint;
#[cfg(test)]
pub use path::CoverageRoute;
pub mod planes;
mod prepared;
pub mod present;
mod programs;
mod projective;
mod raster;
mod reduce;
mod resident;
mod resolve;
pub mod shaders;
mod shadow;
mod space_convert;
mod stroke_abi;
pub mod surface_control;
mod upload;
#[cfg(all(unix, not(target_vendor = "apple")))]
mod vulkan_fast;

use cherenkov::Instant;
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(target_os = "android")]
use waterui_contract::contract_violation;
use wgpu::util::DeviceExt;
#[cfg(target_os = "android")]
use wgpu_external_frame::ahardware_buffer::{DeviceRequestError, DeviceRequirements};

use crate::interop::ExternalFrame;
use crate::{
    CreationPhase, CreationPoint, GpuConfig, GpuInfo, GpuTarget, ScratchFormat, TimestampSupport,
    names,
};
use bitmap::BitmapKey;
use cherenkov::{
    ContentOp, EngineError, FontData as EngineFontData, FontId, Frame, FrameId, FrameRedraw,
    FrameStats, FrameTime, FrameTiming, ImageId, ImageUpload, LayerId, MemoryUsage,
    OffscreenFormat, PassTiming, Pressure, ProducerId, Readback, RenderError, Renderer,
    ResourceError, ResourceId, SurfaceError, SurfaceFrame, SurfaceId, SurfaceInfo, Visibility,
};
/// The export pool's platform type: the bounded dma-buf pool on Linux
/// (#1687), an uninhabited stand-in elsewhere.
#[cfg(target_os = "linux")]
use dmabuf_export::Pool as ExportPool;
use glyph::{Atlas, FontData, PendingRaster, PreparedFont};
use lower::{
    BackdropGroupInfo, ContentData, Frame as LoweredFrame, GlyphContext, Lowered, Lowering,
    PipelineKind, ShaderVariant, Source, Target,
};
use shaders::{backdrop_effect_text, content_effect_text};

/// Stands in for the dma-buf export pool where dma-buf does not exist: no
/// value exists, so no surface there has an export pool.
#[cfg(not(target_os = "linux"))]
struct ExportPool(core::convert::Infallible);

/// The pipeline bound for a pass range: engine pipelines and the external
/// frame pipeline are mutually exclusive, so an engine range always rebinds
/// after an external one and vice versa.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    Engine(PipelineKind, ShaderVariant),
    /// A coverage-order pass's partial-phase pipeline: its phase (plain,
    /// analytic, or combined analytic+shadow) and whether it uses the cell
    /// module (`true`) for GPU-routed ranges.
    Coverage(CoveragePhase, bool),
    /// A no-depth analytic painter pass: `(has_shadow, rect_only)`.
    PainterAnalytic(bool, bool),
    /// A register-light `Simple` `SrcOver` pass with no general shapes (`PASS_GENERAL_SHAPE == 0`).
    PainterRect,
    External,
    /// The projective composite: `(replace, affine)`.
    Projective(bool, bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CoveragePhase {
    Opaque = 0,
    Partial = 1,
    PartialAnalytic = 2,
    PartialShadow = 3,
}

/// The instance-index bound a coverage-order pass may assign: `shader.wgsl`
/// derives each depth as `bitcast<f32>(0x3e000000u + ii * 8u)`, injective —
/// and below 0.5 — only while `ii` is under this bound. The lowering fails
/// rather than alias two instances to one depth.
pub const MAX_PASS_INSTANCES: usize = 1 << 21;

#[derive(Clone, Copy)]
enum CoveragePass {
    Painter(bool),
    PainterRect,
    PainterAnalytic,
    PainterAnalyticRect,
    Coverage(CoveragePhase),
}

impl CoveragePass {
    const fn topology(self) -> wgpu::PrimitiveTopology {
        match self {
            Self::Painter(_) | Self::PainterRect | Self::Coverage(CoveragePhase::Partial) => {
                wgpu::PrimitiveTopology::TriangleList
            }
            Self::PainterAnalytic
            | Self::PainterAnalyticRect
            | Self::Coverage(
                CoveragePhase::Opaque
                | CoveragePhase::PartialAnalytic
                | CoveragePhase::PartialShadow,
            ) => wgpu::PrimitiveTopology::TriangleStrip,
        }
    }

    /// The index of the pass's program in `programs::ENGINE`.
    const fn program(self) -> usize {
        match self {
            Self::Painter(_) => 0,
            Self::Coverage(CoveragePhase::Opaque) => 1,
            Self::Coverage(CoveragePhase::Partial) => 2,
            Self::Coverage(CoveragePhase::PartialAnalytic | CoveragePhase::PartialShadow) => 3,
            Self::PainterAnalytic => 4,
            Self::PainterRect => 5,
            Self::PainterAnalyticRect => 6,
        }
    }

    const fn blend(self) -> Option<wgpu::BlendState> {
        match self {
            Self::Painter(false)
            | Self::PainterRect
            | Self::PainterAnalytic
            | Self::PainterAnalyticRect
            | Self::Coverage(
                CoveragePhase::Partial
                | CoveragePhase::PartialAnalytic
                | CoveragePhase::PartialShadow,
            ) => Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            Self::Painter(true) | Self::Coverage(CoveragePhase::Opaque) => None,
        }
    }

    const fn depth(self) -> Option<wgpu::DepthStencilState> {
        match self {
            Self::Painter(_)
            | Self::PainterRect
            | Self::PainterAnalytic
            | Self::PainterAnalyticRect => None,
            Self::Coverage(phase) => Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(matches!(phase, CoveragePhase::Opaque)),
                depth_compare: Some(wgpu::CompareFunction::Greater),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
        }
    }
}

/// The working format: premultiplied linear Display P3 in `Rgba16Float`.
/// Every surface stores it except an offscreen target that requests
/// [`OffscreenFormat::LinearF32`]; projected images, content and shader
/// paint textures, images and tile attachments always do.
const WORKING_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// Fraction denominator of `budget.gpu` reserved as the engine-wide cap for
/// retained picture tiles (1/2 = 256 MiB of the 512 MiB default budget, still
/// bounded by remaining `projective_available()`).
const PICTURE_BUDGET_SHARE: u64 = 2;

/// The closed set of formats a pass renders into, by format slot: the
/// working format, linear/encoded 8-bit scratch formats and an
/// `Rgba32Float` offscreen target. Every format-keyed pipeline and texture array is
/// indexed by [`format_slot`], so surfaces and scratch layers sharing a
/// format share one cell.
const RENDER_FORMATS: [wgpu::TextureFormat; 4] = [
    WORKING_FORMAT,
    wgpu::TextureFormat::Rgba8Unorm,
    wgpu::TextureFormat::Rgba32Float,
    wgpu::TextureFormat::Rgba8UnormSrgb,
];

/// The slot of `format` in [`RENDER_FORMATS`].
///
/// # Panics
/// When `format` is not one the engine renders into: every pass target is
/// created in one of them, so another format is an engine bug.
const fn format_slot(format: wgpu::TextureFormat) -> usize {
    match format {
        wgpu::TextureFormat::Rgba16Float => 0,
        wgpu::TextureFormat::Rgba8Unorm => 1,
        wgpu::TextureFormat::Rgba32Float => 2,
        wgpu::TextureFormat::Rgba8UnormSrgb => 3,
        _ => panic!("the engine renders only into RENDER_FORMATS"),
    }
}

/// One cell per [`RENDER_FORMATS`] slot.
type FormatCells<T> = [T; RENDER_FORMATS.len()];

/// The device features an `Rgba32Float` surface needs: blending into it,
/// and filtered sampling of the captures and backdrop copies taken from it
/// (the engine's group-1 textures are filterable). Device creation enables
/// them wherever the adapter offers them.
fn float32_target_features() -> wgpu::Features {
    wgpu::Features::FLOAT32_BLENDABLE | wgpu::Features::FLOAT32_FILTERABLE
}

/// The storage format of a surface on `target`, or the error naming the
/// device features it lacks — never a substitute format. Only an
/// offscreen target chooses its format; every other target is handed to
/// a host or a compositor in the working format.
fn surface_format(
    device: &wgpu::Device,
    target: &GpuTarget,
) -> Result<wgpu::TextureFormat, SurfaceError> {
    let GpuTarget::Offscreen(offscreen) = target else {
        return Ok(WORKING_FORMAT);
    };
    match offscreen.format {
        OffscreenFormat::LinearF16 => Ok(WORKING_FORMAT),
        format @ OffscreenFormat::LinearF32 => {
            let missing = float32_target_features() & device.features().complement();
            if missing.is_empty() {
                Ok(wgpu::TextureFormat::Rgba32Float)
            } else {
                Err(SurfaceError::UnsupportedFormat {
                    format,
                    missing: missing.to_string(),
                })
            }
        }
    }
}

/// Amortize Metal's limited number of counter sample buffers across frames.
/// Each range remains exclusive until its frame's readback completes.
const TIMESTAMP_FRAMES_PER_SET: u32 = 64;
/// Flush completed timestamp queries in one batched resolve once half of a
/// query set's slots are occupied, keeping the active pool non-empty without
/// per-frame resolve submissions or per-frame GPU query-copy stalls.
const TIMESTAMP_BATCH_FLUSH: usize = (TIMESTAMP_FRAMES_PER_SET as usize) / 2;

const TARGET_USAGES: wgpu::TextureUsages = wgpu::TextureUsages::from_bits_retain(
    wgpu::TextureUsages::RENDER_ATTACHMENT.bits()
        | wgpu::TextureUsages::COPY_SRC.bits()
        | wgpu::TextureUsages::COPY_DST.bits()
        | wgpu::TextureUsages::TEXTURE_BINDING.bits(),
);

/// Linear sRGB (BT.709 primaries, D65) to CIE XYZ — the oracle's
/// `SRGB_TO_XYZ`.
const SRGB_TO_XYZ: [[f64; 3]; 3] = [
    [
        0.412_390_799_265_959_4,
        0.357_584_339_383_878,
        0.180_480_788_401_834_3,
    ],
    [
        0.212_639_005_871_510_4,
        0.715_168_678_767_756,
        0.072_192_315_360_733_7,
    ],
    [
        0.019_330_818_715_591_8,
        0.119_194_779_410_625_9,
        0.950_532_152_249_660_5,
    ],
];

/// CIE XYZ to linear Display P3 (`P3_TO_XYZ` inverted), precomputed.
const XYZ_TO_P3: [[f64; 3]; 3] = [
    [
        2.493_496_911_941_425,
        -0.931_383_617_919_123_9,
        -0.402_710_784_450_716_2,
    ],
    [
        -0.829_488_969_561_574_7,
        1.762_664_060_318_226_3,
        0.023_624_685_848_943_6,
    ],
    [
        0.035_845_830_243_784_5,
        -0.076_172_389_268_041_4,
        0.956_884_524_007_687_1,
    ],
];

/// The row pitch of a readback buffer holding `width` texels of
/// `format`: the tight row rounded up to the copy alignment.
fn readback_pitch(format: wgpu::TextureFormat, width: u32) -> u32 {
    let texel = u32::try_from(texel_bytes(format)).expect("a texel size fits in u32");
    (width * texel).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

/// The pixels of a mapped readback of a `size` surface stored in
/// `format`, `pitch` bytes apart, in the linear working space: f16 texels
/// widen exactly, f32 texels are taken as stored, and a surface storing
/// sRGB-encoded values decodes from `storage`.
fn decode_readback(
    data: &[u8],
    (format, storage): (wgpu::TextureFormat, cherenkov::BlendSpace),
    (width, height): (u32, u32),
    pitch: u32,
) -> Vec<[f32; 4]> {
    let mut pixels = decode_texels(data, format, (width, height), pitch);
    if storage == cherenkov::BlendSpace::SrgbEncoded {
        filtrate_core::space::from_srgb(&mut pixels);
    }
    pixels
}

/// The texels of a mapped readback, as stored.
fn decode_texels(
    data: &[u8],
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
    pitch: u32,
) -> Vec<[f32; 4]> {
    let tight = width as usize * usize::try_from(texel_bytes(format)).expect("a texel fits usize");
    let rows = (0..height).map(|row| {
        let start = (row * pitch) as usize;
        &data[start..start + tight]
    });
    match format {
        wgpu::TextureFormat::Rgba16Float => rows
            .flat_map(|row| row.as_chunks::<8>().0)
            .map(|texel| {
                let bits: [u16; 4] = bytemuck::cast(*texel);
                bits.map(|channel| half::f16::from_bits(channel).to_f32())
            })
            .collect(),
        wgpu::TextureFormat::Rgba32Float => rows
            .flat_map(|row| row.as_chunks::<16>().0)
            .map(|texel| bytemuck::cast::<[u8; 16], [f32; 4]>(*texel))
            .collect(),
        _ => unreachable!("a surface stores the working format or Rgba32Float"),
    }
}

/// Whether `pass` draws in coverage order: a surface pass of plain
/// source-over fills with at least one opaque interior, front to back
/// against the coverage depth.
fn coverage_order(pass: &lower::Pass) -> bool {
    pass.has_opaque_interior
        && matches!(pass.target, Target::Part(_))
        && !pass.ranges.is_empty()
        && pass.ranges.iter().all(|range| {
            range.pipeline == PipelineKind::SrcOver
                && matches!(range.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
                && range.source.is_none()
                && range.image.is_none()
                && range.mask.is_none()
        })
}

/// Whether `pass` draws analytic solid paths directly without a coverage
/// depth attachment (low-overdraw analytic passes such as line charts).
fn painter_analytic(pass: &lower::Pass) -> bool {
    !pass.has_opaque_interior
        && pass.has_analytic_path
        && matches!(pass.target, Target::Part(_))
        && !pass.ranges.is_empty()
        && pass.ranges.iter().all(|range| {
            range.gpu.is_none()
                && range.pipeline == PipelineKind::SrcOver
                && matches!(range.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
                && range.source.is_none()
                && range.image.is_none()
                && range.mask.is_none()
        })
}

/// Whether an instance samples a coverage cell from the R8 atlas via `uv[0..2]`.
#[inline]
const fn uses_atlas_cell(kind: u32, uv_x: f32) -> bool {
    matches!(kind, instance::KIND_GLYPH | instance::KIND_REGION)
        || (kind == instance::KIND_SHADOW && uv_x > 0.0)
}

/// Maps a local `Simple` instance index from `pass.ranges` to its post-hoist
/// index after each wave's `Shadow` ranges have been emitted ahead of that
/// wave's `Simple` ranges.
fn remap_hoisted_simple_index(
    src_index: u32,
    ranges: &[lower::DrawRange],
    waves: &[lower::HoistedWave],
) -> u32 {
    for wave in waves {
        let wave_end = wave.inst_start + wave.shadow_count + wave.simple_count;
        if src_index < wave_end {
            let mut dst = wave.inst_start + wave.shadow_count;
            for range in &ranges[wave.range_start as usize..wave.range_end as usize] {
                if range.variant != ShaderVariant::Simple {
                    continue;
                }
                if src_index < range.instances.end {
                    debug_assert!(src_index >= range.instances.start);
                    return dst + (src_index - range.instances.start);
                }
                dst += range.instances.end - range.instances.start;
            }
            break;
        }
    }
    debug_assert!(
        false,
        "KIND_POLYGON source index {src_index} outside hoisted simple ranges"
    );
    src_index
}

fn emit_hoisted_pass_ranges(
    instances: &[instance::Instance],
    ranges: &[lower::DrawRange],
    waves: &[lower::HoistedWave],
    put: &mut impl FnMut(&[u8]),
) {
    for wave in waves {
        let slice = &ranges[wave.range_start as usize..wave.range_end as usize];
        for variant in [ShaderVariant::Shadow, ShaderVariant::Simple] {
            for range in slice {
                if range.variant == variant {
                    let s = range.instances.start as usize;
                    let e = range.instances.end as usize;
                    if s < e {
                        put(bytemuck::cast_slice(&instances[s..e]));
                    }
                }
            }
        }
    }
}

/// Streams a surface's instance table into `put`, reordering any pass with
/// non-empty `hoisted_waves` on the fly so each wave emits its `Shadow` ranges
/// ahead of its `Simple` ranges without mutating `frame.instances`.
fn write_surface_instances(frame: &lower::Frame, inst_base: u32, mut put: impl FnMut(&[u8])) {
    enum SpanKind {
        HoistedPass,
        TierRemap,
    }
    if frame.compact_glyphs.is_active() {
        let slice = frame.compact_glyphs.as_slice();
        if !slice.is_empty() {
            put(bytemuck::cast_slice(slice));
        }
        return;
    }
    let mut hoisted_count = 0usize;
    let mut single_hoisted = 0usize;
    for (pi, pass) in frame.passes.iter().enumerate() {
        if coverage_order(pass) && !pass.hoisted_waves.is_empty() {
            hoisted_count += 1;
            single_hoisted = pi;
        }
    }
    if hoisted_count == 0 {
        if !frame.instances.is_empty() {
            put(bytemuck::cast_slice(&frame.instances));
        }
        return;
    }
    if hoisted_count == 1
        && frame.passes[single_hoisted]
            .tier_ranges
            .iter()
            .all(std::ops::Range::is_empty)
    {
        let pass = &frame.passes[single_hoisted];
        let start = pass.ranges[0].instances.start as usize;
        let end = pass.ranges[pass.ranges.len() - 1].instances.end as usize;
        if start > 0 {
            put(bytemuck::cast_slice(&frame.instances[..start]));
        }
        emit_hoisted_pass_ranges(
            &frame.instances,
            &pass.ranges,
            &pass.hoisted_waves,
            &mut put,
        );
        if end < frame.instances.len() {
            put(bytemuck::cast_slice(&frame.instances[end..]));
        }
        return;
    }
    let mut spans: Vec<(usize, usize, usize, SpanKind)> = Vec::new();
    for (pi, pass) in frame.passes.iter().enumerate() {
        if !coverage_order(pass) || pass.hoisted_waves.is_empty() {
            continue;
        }
        let pass_start = pass.ranges[0].instances.start as usize;
        let pass_end = pass.ranges[pass.ranges.len() - 1].instances.end as usize;
        spans.push((pass_start, pass_end, pi, SpanKind::HoistedPass));
        for tier in &pass.tier_ranges {
            if !tier.is_empty() {
                spans.push((
                    tier.start as usize,
                    tier.end as usize,
                    pi,
                    SpanKind::TierRemap,
                ));
            }
        }
    }
    spans.sort_unstable_by_key(|&(start, _, _, _)| start);
    let mut cursor = 0usize;
    for (start, end, pi, kind) in spans {
        if cursor < start {
            put(bytemuck::cast_slice(&frame.instances[cursor..start]));
        }
        let pass = &frame.passes[pi];
        match kind {
            SpanKind::HoistedPass => {
                emit_hoisted_pass_ranges(
                    &frame.instances,
                    &pass.ranges,
                    &pass.hoisted_waves,
                    &mut put,
                );
            }
            SpanKind::TierRemap => {
                for inst in &frame.instances[start..end] {
                    let mut remapped = *inst;
                    let local = inst.meta[2] - inst_base;
                    remapped.meta[2] = inst_base
                        + remap_hoisted_simple_index(local, &pass.ranges, &pass.hoisted_waves);
                    put(bytemuck::bytes_of(&remapped));
                }
            }
        }
        cursor = end;
    }
    if cursor < frame.instances.len() {
        put(bytemuck::cast_slice(&frame.instances[cursor..]));
    }
}

/// The `wgpu` format for a [`ScratchFormat`].
const fn scratch_wgpu(format: ScratchFormat) -> wgpu::TextureFormat {
    match format {
        ScratchFormat::Content | ScratchFormat::LinearF16 => wgpu::TextureFormat::Rgba16Float,
        ScratchFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
    }
}

/// The pass-report spelling of a texture format.
const fn format_name(format: wgpu::TextureFormat) -> &'static str {
    match format {
        wgpu::TextureFormat::Rgba16Float => "rgba16float",
        wgpu::TextureFormat::Rgba8Unorm => "rgba8unorm",
        wgpu::TextureFormat::Rgba8UnormSrgb => "rgba8unorm-srgb",
        wgpu::TextureFormat::Rgba32Float => "rgba32float",
        _ => "unknown",
    }
}

/// One isolation scratch or backdrop texture.
#[derive(Clone)]
struct ScratchTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

impl ScratchTarget {
    /// Resident texel bytes at the texture's format.
    fn bytes(&self) -> u64 {
        target_bytes(self, 0)
    }
}

/// Returns freed Android Bionic Scudo pages (e.g. after Mali SPIR-V pipeline
/// compilation or `trim()`) to the kernel so transient compiler arenas do not
/// stay resident in process PSS.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[cfg_attr(not(target_os = "android"), allow(clippy::missing_const_for_fn))]
pub fn purge_android_allocator() {
    #[cfg(target_os = "android")]
    {
        unsafe extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        const M_PURGE: libc::c_int = -101;
        const M_PURGE_ALL: libc::c_int = -104;
        // SAFETY: `mallopt` is a standard Bionic allocator hint taking two ints.
        unsafe {
            if mallopt(M_PURGE_ALL, 0) == 0 {
                let _ = mallopt(M_PURGE, 0);
            }
        }
    }
}

/// Transient `Depth32Float` coverage-order depth buffer.
///
/// On Metal this is a memoryless attachment whose `allocatedSize()` is zero.
/// On Vulkan tile GPUs that expose `LAZILY_ALLOCATED` memory, it is backed by
/// a dedicated lazy allocation wrapped via `create_texture_from_hal` so
/// `gpu-allocator` never reserves an ~8–9 MiB RAM block for a render-pass-only
/// depth buffer, and `resident_bytes()` reports `vkGetDeviceMemoryCommitment`.
struct CoverageDepth {
    #[cfg_attr(
        not(target_vendor = "apple"),
        expect(
            dead_code,
            reason = "owns the wgpu texture and dedicated lazy Vulkan memory while view is live"
        )
    )]
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    /// Dedicated `LAZILY_ALLOCATED` handle owned by `texture`
    /// (`TextureMemory::Dedicated`); queried only while `texture` is live.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    lazy_mem: Option<(ash::Device, ash::vk::DeviceMemory)>,
}

impl CoverageDepth {
    fn resident_bytes(&self) -> u64 {
        #[cfg(target_vendor = "apple")]
        {
            use objc2_metal::MTLResource;
            // SAFETY: the native texture is only inspected while its guard lives.
            if let Some(native) = unsafe { self.texture.as_hal::<wgpu::hal::api::Metal>() } {
                return native.raw_handle().allocatedSize() as u64;
            }
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some((vk_device, memory)) = &self.lazy_mem {
            // SAFETY: `memory` is owned by `self.texture` and alive for `&self`.
            return unsafe { vk_device.get_device_memory_commitment(*memory) };
        }
        u64::from(self.width) * u64::from(self.height) * 4
    }
}

fn create_coverage_depth(device: &wgpu::Device, size: (u32, u32)) -> CoverageDepth {
    let extent = wgpu::Extent3d {
        width: size.0,
        height: size.1,
        depth_or_array_layers: 1,
    };
    let usages = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TRANSIENT_ATTACHMENT;
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if let Some(depth) = create_vulkan_lazy_coverage_depth(device, extent, usages) {
        return depth;
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("coverage depth"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: usages,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    CoverageDepth {
        texture,
        view,
        width: size.0,
        height: size.1,
        #[cfg(all(unix, not(target_vendor = "apple")))]
        lazy_mem: None,
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
#[expect(
    clippy::too_many_lines,
    reason = "creates a dedicated LAZILY_ALLOCATED Vulkan D32_SFLOAT image and hands ownership to wgpu-hal with rollback"
)]
fn create_vulkan_lazy_coverage_depth(
    device: &wgpu::Device,
    extent: wgpu::Extent3d,
    usages: wgpu::TextureUsages,
) -> Option<CoverageDepth> {
    use ash::vk;
    // SAFETY: `device` is a live wgpu device; when backed by Vulkan, the raw
    // image and dedicated `LAZILY_ALLOCATED` memory are transferred into
    // wgpu-hal's `TextureMemory::Dedicated`, which frees both on drop.
    let (texture, vk_device, memory) = unsafe {
        let hal_device = device.as_hal::<wgpu::hal::vulkan::Api>()?;
        let raw_inst = hal_device.shared_instance().raw_instance();
        let phys = hal_device.raw_physical_device();
        let raw_device = hal_device.raw_device();
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::D32_SFLOAT)
            .extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
                    | vk::ImageUsageFlags::TRANSIENT_ATTACHMENT,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = raw_device.create_image(&image_info, None).ok()?;
        let reqs = raw_device.get_image_memory_requirements(image);
        let mem_props = raw_inst.get_physical_device_memory_properties(phys);
        let count = usize::try_from(mem_props.memory_type_count).expect("memory type count");
        let mem_type = mem_props.memory_types[..count]
            .iter()
            .enumerate()
            .find(|(idx, ty)| {
                (reqs.memory_type_bits & (1 << idx)) != 0
                    && ty.property_flags.contains(
                        vk::MemoryPropertyFlags::DEVICE_LOCAL
                            | vk::MemoryPropertyFlags::LAZILY_ALLOCATED,
                    )
            })
            .or_else(|| {
                mem_props.memory_types[..count]
                    .iter()
                    .enumerate()
                    .find(|(idx, ty)| {
                        (reqs.memory_type_bits & (1 << idx)) != 0
                            && ty
                                .property_flags
                                .contains(vk::MemoryPropertyFlags::LAZILY_ALLOCATED)
                    })
            })
            .map(|(idx, _)| u32::try_from(idx).expect("memory type index fits u32"));
        let Some(memory_type_index) = mem_type else {
            raw_device.destroy_image(image, None);
            return None;
        };
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut dedicated);
        let Ok(memory) = raw_device.allocate_memory(&alloc_info, None) else {
            raw_device.destroy_image(image, None);
            return None;
        };
        if raw_device.bind_image_memory(image, memory, 0).is_err() {
            raw_device.free_memory(memory, None);
            raw_device.destroy_image(image, None);
            return None;
        }
        let vk_device = raw_device.clone();
        let hal_tex = hal_device.texture_from_raw(
            image,
            &wgpu::hal::TextureDescriptor {
                label: Some("coverage depth"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::wgt::TextureUses::DEPTH_WRITE | wgpu::wgt::TextureUses::DEPTH_READ,
                memory_flags: wgpu::hal::MemoryFlags::TRANSIENT,
                texture_binding_view_dimension: None,
                view_formats: Vec::new(),
            },
            None,
            wgpu::hal::vulkan::TextureMemory::Dedicated(memory),
        );
        drop(hal_device);
        let texture = device.create_texture_from_hal::<wgpu::hal::vulkan::Api>(
            hal_tex,
            &wgpu::TextureDescriptor {
                label: Some("coverage depth"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: usages,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            wgpu::wgt::TextureUses::UNINITIALIZED,
            true,
        );
        (texture, vk_device, memory)
    };
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    Some(CoverageDepth {
        texture,
        view,
        width: extent.width,
        height: extent.height,
        lazy_mem: Some((vk_device, memory)),
    })
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn clear_texture_transparent(
    encoder: &mut wgpu::CommandEncoder,
    label: &str,
    view: &wgpu::TextureView,
) {
    let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn transition_texture_use(
    encoder: &mut wgpu::CommandEncoder,
    texture: &wgpu::Texture,
    state: wgpu::TextureUses,
) {
    encoder.transition_resources(
        std::iter::empty(),
        std::iter::once(wgpu::TextureTransition {
            texture,
            selector: None,
            state,
        }),
    );
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn prepare_vulkan_fast_textures(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    surf: &mut SurfaceState,
    atlas: &mut Atlas,
    dummy: &wgpu::Texture,
    dummy_view: &wgpu::TextureView,
    dummy_state: &mut FastPassState,
) {
    let need_color_init = surf.fast_pass == FastPassState::NeedsInit;
    let need_color_transition = surf.fast_pass == FastPassState::NeedsTransition;
    let need_dummy = *dummy_state == FastPassState::NeedsInit;
    let need_atlas_clear = atlas.needs_clear_init();
    let need_atlas_transition = !atlas.is_texture_initialized();
    let need_init = need_color_init || need_dummy || need_atlas_clear || need_atlas_transition;
    if !(need_init || need_color_transition) {
        return;
    }
    let mut setup = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("vulkan fast setup"),
    });
    if need_color_init {
        clear_texture_transparent(&mut setup, "vulkan fast target init", &surf.view);
        surf.fast_pass = FastPassState::Ready;
    } else if need_color_transition {
        // The target is already initialized in wgpu-core and may hold retained
        // pixels that partial damage depends on; transition it back to
        // `COLOR_TARGET` without clearing its contents.
        transition_texture_use(&mut setup, &surf.target, wgpu::TextureUses::COLOR_TARGET);
        surf.fast_pass = FastPassState::Ready;
    }
    if need_dummy {
        clear_texture_transparent(&mut setup, "vulkan fast dummy init", dummy_view);
        transition_texture_use(&mut setup, dummy, wgpu::TextureUses::RESOURCE);
        *dummy_state = FastPassState::Ready;
    }
    if need_atlas_clear {
        clear_texture_transparent(&mut setup, "vulkan fast atlas init", atlas.view());
        transition_texture_use(&mut setup, atlas.texture(), wgpu::TextureUses::RESOURCE);
        atlas.mark_texture_initialized();
    } else if need_atlas_transition {
        transition_texture_use(&mut setup, atlas.texture(), wgpu::TextureUses::RESOURCE);
        atlas.mark_texture_initialized();
    }
    queue.submit([setup.finish()]);
    if need_init {
        // Recycle the one-time init CommandEncoder before the frame's encoder
        // is created so wgpu-core reuses a single VkCommandPool (~1 MiB PSS each).
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
    }
}

/// A GPU-resident image registered with the engine.
pub struct GpuImage {
    revision: u64,
    /// Per-texel colour conversion flags, packed above sampling in image paints.
    pub sampling_flags: u32,
    /// The texture holding source texels.
    pub texture: wgpu::Texture,
    /// Its view for bind group 1.
    pub view: wgpu::TextureView,
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
}

impl GpuImage {
    /// The texture's storage bytes: its format's blocks over the
    /// allocated extent.
    pub fn bytes(&self) -> u64 {
        image_storage::bytes(&self.texture)
    }
}

pub struct GpuBitmap {
    pub(super) image: GpuImage,
    pub(super) em: kurbo::Rect,
}

/// Validated painter commands; uploads may change their instance contents.
struct PainterReplay {
    bind0: wgpu::BindGroup,
    bind1: wgpu::BindGroup,
    offset: u32,
    base: u32,
    format: wgpu::TextureFormat,
    ranges: Vec<(ShaderVariant, std::ops::Range<u32>)>,
    bundle: wgpu::RenderBundle,
}

/// Outcome of attempting direct Metal/Vulkan single-pass encoding.
#[cfg(unix)]
enum FastEncode {
    Skipped,
    Untimed,
    Timed(u32),
}

/// Shader specialization supported by direct Metal/Vulkan multi-range fast passes.
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastVariant {
    Simple,
    SimpleReplace,
    Shadow,
    Gradient,
}

/// One draw call in a direct Metal/Vulkan multi-range fast pass.
#[cfg(unix)]
#[derive(Clone, Copy)]
struct FastDraw {
    variant: FastVariant,
    first_instance: u32,
    instance_count: u32,
}

/// Tracks `SurfaceState::target` (and `dummy`) readiness for direct native
/// single-pass encoding (`metal_fast` / `vulkan_fast`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastPassState {
    /// Texture has never been initialized through `wgpu-core` and needs a
    /// one-time clear pass before direct native encoding.
    NeedsInit,
    /// Texture is initialized in `wgpu-core` (and may hold retained pixels
    /// that partial damage must preserve), but may have left `COLOR_TARGET`
    /// layout (e.g. after readback or presentation) and needs a
    /// content-preserving layout transition back to `COLOR_TARGET`.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    NeedsTransition,
    /// Texture is initialized and in `COLOR_TARGET` layout.
    Ready,
}

/// One surface's GPU-side state.
struct SurfaceState {
    window: Option<present::WindowSurface>,
    /// Whether the target exposes a system-compositor parent, so eligible
    /// layers are promoted onto planes (`GpuRenderer::planes`).
    promotes: bool,
    /// This frame's promotion decision; empty unless `promotes`.
    plan: planes::Plan,
    /// A discarded plan must be lowered again before any presentation.
    plan_dirty: bool,
    /// Tree version of the retained engine parts, excluding plane poses.
    plane_stamp: u64,
    /// Resource version of those parts.
    plane_resources: (u64, u64, u64),
    /// Surface-level dependencies absent from the layer tree's stamps.
    plane_clear: cherenkov::WorkingColor,
    plane_size: (u32, u32),
    /// The space the surface's parts store their pixels in — the latest
    /// lowered frame's storage space, which every blit and readback of
    /// a part decodes from.
    storage_space: cherenkov::BlendSpace,
    /// Source observations and immutable captures for recorded planes.
    static_layers: FxHashMap<LayerId, planes::static_layer::Observation>,
    static_walk: Vec<(LayerId, kurbo::Affine)>,
    /// Engine parts above the first (`target` is part 0): one per promoted
    /// plane with layers painted above it, at the surface size.
    parts: Vec<(wgpu::Texture, wgpu::TextureView)>,
    part_ranges: Vec<present::ColorRange>,
    #[cfg(target_os = "android")]
    part_damage: Vec<cherenkov::damage::Region>,
    #[cfg(target_os = "android")]
    part_painted: Vec<cherenkov::damage::Region>,
    /// Texture-target hand-off: each rendered texture goes to the host.
    textures: Option<std::sync::mpsc::Sender<wgpu::Texture>>,
    ranges: Option<std::sync::mpsc::Sender<present::ColorRange>>,
    refresh: cherenkov::FrameRate,
    present_pending: bool,
    #[cfg(target_os = "android")]
    present_generation: u64,
    /// The last display properties the frame carried — a change triggers
    /// the window's output re-selection (#98).
    display: cherenkov::Display,
    size: (u32, u32),
    /// The target's storage format, and every part's and plane capture's:
    /// [`WORKING_FORMAT`] unless an offscreen target requested another.
    format: wgpu::TextureFormat,
    target: wgpu::Texture,
    view: wgpu::TextureView,
    /// Scratch textures keyed by the planner's reusable physical slots.
    scratch: FxHashMap<usize, ScratchTarget>,
    /// Transient depth for opaque regions; cleared and discarded in one pass.
    coverage_depth: Option<CoverageDepth>,
    /// Backdrop copies for blend composites, by the [`format_slot`] of the
    /// target they copy.
    backdrop: [Option<ScratchTarget>; RENDER_FORMATS.len()],
    /// Clear colour currently stored across every texel of `backdrop[slot]`,
    /// when a freshly-cleared target populated it without a texture copy.
    backdrop_cleared: [Option<[f32; 4]>; RENDER_FORMATS.len()],
    /// The staged resolves' shared 1:1 device copies: every reduced
    /// capture with looked-through composites to apply first copies its
    /// device rect into the slot of its format, draws the composites
    /// over it and resolves from it — its contents die with that pass's
    /// resolve, so one texture per format serves every group, within
    /// and across frames. The slots are the captures' [`format_slot`]s.
    /// Each grows, never shrinks, to the largest staged device rect of
    /// its format.
    staging: [Option<ScratchTarget>; RENDER_FORMATS.len()],
    /// The staged-resolve bind group beside each staging slot: every
    /// staged resolve binds the same globals buffer and staging view at
    /// a dynamic offset, so one bind per slot serves all of them. It is
    /// dropped and rebuilt with its texture — a stale entry would keep
    /// the replaced view alive after the accounting says it is freed.
    /// The per-region bind caches hold only direct resolves.
    staging_bind: [Option<resolve::Bind>; RENDER_FORMATS.len()],
    /// Backdrop groups registered on this surface by raw id.
    backdrop_groups: FxHashMap<u64, BackdropGroupState>,
    anchor_scratch: lower::AnchorScratch,
    /// Path emission buffers, lent to each lowering so their capacity
    /// carries across frames; released by a critical trim.
    raster_scratch: path::EmitScratch,
    layers: FxHashMap<LayerId, ContentData>,
    /// GPU producer bindings by layer (`cherenkov::GpuContent`): a layer
    /// binds one producer, a producer serves bindings on any surface,
    /// and every binding samples the producer's current frame.
    bindings: FxHashMap<LayerId, gpu_content::Binding>,
    /// Hosted system layers by layer (`cherenkov::HostedLayers`): shown
    /// only on planes. Lowering never sees them — the map reaches nothing
    /// but the plan's candidates and the plane stack.
    hosted: FxHashMap<LayerId, planes::HostedBinding>,
    shader_textures: FxHashMap<std::sync::Arc<paint::Key>, paint::Texture>,
    frame: LoweredFrame,
    /// Image lifetimes and attachment assignment before allocation. Every
    /// backend has read dependencies; native executors also assign tile slots.
    composition: composite::plan::ExecutionPlan,
    composition_cache: composite::cache::Cache,
    draw_demand: composite::demand::Demand,
    command_damage: damage::Commands,
    propagated_damage: composite::demand::Changes,
    repaint_clears: repaint::Clears,
    #[cfg(target_vendor = "apple")]
    tile_targets: composite::metal::Attachments,
    /// This frame's offsets into the shared buffers: instances and globals
    /// (256-byte slots) are laid out surface by surface so one upload covers
    /// every dirty surface.
    inst_base: u32,
    globals_base: u32,
    /// Instance count uploaded for the current frame (preserved after detaching
    /// a zero-copy direct-upload instance slot).
    uploaded_instances: u32,
    /// Eligibility for zero-copy direct-slot instance emission on the next
    /// frame: `0` means not yet observed or read-back required (stay on CPU
    /// `Vec<Instance>`); `> 0` is the previous frame's instance count that
    /// completed without reading back from `frame.instances`.
    direct_instance_hint: usize,
    /// Minimum instance capacity required after a direct GPU slot overflowed on
    /// an earlier frame's `reserve(...)`; keeps remaining ring slots unattached
    /// until grown to fit, then clears once a direct frame completes cleanly.
    direct_reserve_floor: usize,
    /// Eligibility for compact 32-byte solid-glyph emission (`glyph_fast.wgsl`)
    /// on the next frame: `0` means use full 176-byte `Instance`; `> 0` is the
    /// previous frame's pure-glyph count.
    #[cfg(not(target_arch = "wasm32"))]
    compact_glyph_hint: usize,
    /// Cooldown frames before retrying direct GPU-buffer emission after a frame
    /// read back from a directly attached instance buffer (avoids oscillating
    /// every other frame on scenes whose lowering/damage touches `instances`).
    direct_read_cooldown: u8,
    /// Exponential backoff ceiling for `direct_read_cooldown` (16 -> 32 -> 64 -> 128 -> 255),
    /// reset once a directly attached frame completes without reading back.
    direct_read_backoff: u8,
    /// Direct Metal/Vulkan single-pass readiness for `target`.
    fast_pass: FastPassState,
    /// Bumped whenever a scratch or backdrop texture is (re)created — a
    /// cached group-1 bind group referencing the old view must rebuild.
    bind_gen: u64,
    /// Group-1 bind groups keyed by `(source, backdrop, image,
    /// mask texture)`, reused across frames while `binds1_stamp` is
    /// current.
    binds1: FxHashMap<Bind1Key, wgpu::BindGroup>,
    /// Cached `(None, None, None, None)` group-1 bind group for the common
    /// un-textured pass fast path.
    default_bind1: Option<wgpu::BindGroup>,
    /// Cached render bundles for replayable painter passes; keeps up to
    /// `upload::DIRECT_SLOTS` entries per pass so direct-upload `bind0`
    /// ping-ponging hits instead of rebuilding a bundle every frame.
    painter_replays: FxHashMap<usize, Vec<PainterReplay>>,
    /// The `(bind_gen, images_gen, mask_texture_gen)` triple `binds1` was
    /// built under.
    binds1_stamp: (u64, u64, u64),
    /// Projective layers' retained local images (#84), by layer, one per
    /// density bucket.
    projective: FxHashMap<LayerId, Vec<projective::Entry>>,
    /// The local images this frame renders, allocated before encoding.
    realized: Vec<projective::Realize>,
    /// The local images this frame composes.
    composed: Vec<projective::LocalKey>,
    /// Bumped whenever GPU content or an external frame is installed or
    /// resized: local images that sampled one are then stale.
    interop: u64,
    /// The host's announced visibility as the render loop applied it. A
    /// hidden surface is in no frame, and its producers and filters want
    /// no redraw.
    visibility: Visibility,
    /// The surface's host wake-up: the producers and filters its frames
    /// draw wake the host through it, so they stop waking the moment the
    /// host hides the surface.
    waker: cherenkov::CompletionWaker,
}

/// One backdrop region's capture: the mipmapped texture whose mip 0 is
/// level 0 — the resolve's target, optionally filtered in place — and
/// whose deeper mips hold the pyramid's levels.
struct Capture {
    /// The texture and its level-0 view; `width`/`height` are the
    /// allocation's texels, the region size aligned up to the deepest
    /// level's grid.
    target: ScratchTarget,
    /// The whole-pyramid view `backdrop_sample_at` reads; `None` for a
    /// one-level capture, whose `target.view` is read instead.
    source: Option<wgpu::TextureView>,
    /// `levels[k − 1]` is level `k`'s single-mip view, for `k` in `1..n`.
    levels: Vec<wgpu::TextureView>,
    /// `reduces[k − 1]` caches the level `k` step's bind group.
    reduces: Vec<Option<reduce::Bind>>,
}

impl Capture {
    /// The view the member composites sample.
    fn sample_view(&self) -> &wgpu::TextureView {
        self.source.as_ref().unwrap_or(&self.target.view)
    }
}

/// A registered backdrop group: its optional capture filter, its capture
/// spec and the capture textures, one per region (#117 sparse capture),
/// each exactly sized to this frame's region and level count.
struct BackdropGroupState {
    /// The group's filter chain key, when registered with a filter.
    filter: Option<filter::FilterKey>,
    /// The group's capture spec (scale and level count).
    spec: cherenkov::BackdropSpec,
    /// The capture textures indexed by region, empty until a frame
    /// samples the group.
    captures: Vec<Capture>,
    /// Each region's cached resolve bind group.
    resolves: Vec<Option<resolve::Bind>>,
}

impl BackdropGroupState {
    /// Bytes the group's capture textures hold: every region's capture
    /// with its pyramid levels. Staging is the surface's, counted there.
    fn bytes(&self) -> u64 {
        let deep = self.spec.levels().get() - 1;
        self.captures
            .iter()
            .map(|capture| target_bytes(&capture.target, deep))
            .sum()
    }

    /// Keeps the first `regions` regions' textures and bind groups.
    fn truncate(&mut self, regions: usize) {
        self.captures.truncate(regions);
        self.resolves.truncate(regions);
    }
}

impl SurfaceState {
    fn replace_target(&mut self, size: (u32, u32), target: wgpu::Texture, view: wgpu::TextureView) {
        self.command_damage.forget();
        self.fast_pass = FastPassState::NeedsInit;
        self.size = size;
        self.target = target;
        self.view = view;
    }

    fn new(
        window: Option<present::WindowSurface>,
        textures: Option<std::sync::mpsc::Sender<wgpu::Texture>>,
        ranges: Option<std::sync::mpsc::Sender<present::ColorRange>>,
        refresh: cherenkov::FrameRate,
        output: (wgpu::Texture, wgpu::TextureView),
        waker: cherenkov::CompletionWaker,
        promotes: bool,
    ) -> Self {
        let (target, view) = output;
        Self {
            window,
            promotes,
            plan: planes::Plan::default(),
            plane_stamp: 0,
            plane_resources: (0, 0, 0),
            plane_clear: cherenkov::WorkingColor::TRANSPARENT,
            plane_size: (0, 0),
            storage_space: cherenkov::BlendSpace::Linear,
            static_layers: FxHashMap::default(),
            static_walk: Vec::new(),
            plan_dirty: false,
            parts: Vec::new(),
            part_ranges: Vec::new(),
            #[cfg(target_os = "android")]
            part_damage: Vec::new(),
            #[cfg(target_os = "android")]
            part_painted: Vec::new(),
            textures,
            ranges,
            refresh,
            present_pending: false,
            #[cfg(target_os = "android")]
            present_generation: 0,
            display: cherenkov::Display::default(),
            size: (target.width(), target.height()),
            format: target.format(),
            target,
            view,
            scratch: FxHashMap::default(),
            coverage_depth: None,
            backdrop: Default::default(),
            backdrop_cleared: Default::default(),
            staging: Default::default(),
            staging_bind: Default::default(),
            backdrop_groups: FxHashMap::default(),
            anchor_scratch: lower::AnchorScratch::default(),
            raster_scratch: path::EmitScratch::new(),
            layers: FxHashMap::default(),
            bindings: FxHashMap::default(),
            hosted: FxHashMap::default(),
            shader_textures: FxHashMap::default(),
            frame: LoweredFrame::default(),
            composition: composite::plan::ExecutionPlan::default(),
            composition_cache: composite::cache::Cache::default(),
            draw_demand: composite::demand::Demand::default(),
            command_damage: damage::Commands::default(),
            propagated_damage: composite::demand::Changes::default(),
            repaint_clears: repaint::Clears::default(),
            #[cfg(target_vendor = "apple")]
            tile_targets: composite::metal::Attachments::default(),
            inst_base: 0,
            globals_base: 0,
            uploaded_instances: 0,
            direct_instance_hint: 0,
            direct_reserve_floor: 0,
            #[cfg(not(target_arch = "wasm32"))]
            compact_glyph_hint: 0,
            direct_read_cooldown: 0,
            direct_read_backoff: 0,
            fast_pass: FastPassState::NeedsInit,
            bind_gen: 0,
            binds1: FxHashMap::default(),
            default_bind1: None,
            painter_replays: FxHashMap::default(),
            binds1_stamp: (u64::MAX, u64::MAX, u64::MAX),
            projective: FxHashMap::default(),
            realized: Vec::new(),
            composed: Vec::new(),
            interop: 0,
            visibility: Visibility::Visible,
            waker,
        }
    }

    fn lowering_bytes(&self, shared: &mut projective::Memory) -> u64 {
        #[cfg(target_os = "android")]
        let damage_bytes = ((self.part_damage.capacity() + self.part_painted.capacity())
            * std::mem::size_of::<cherenkov::damage::Region>()) as u64
            + self
                .part_damage
                .iter()
                .chain(self.part_painted.iter())
                .map(|region| region.heap_bytes().0)
                .sum::<u64>();
        #[cfg(not(target_os = "android"))]
        let damage_bytes = 0;
        damage_bytes
            + self.composition.bytes()
            + self.composition_cache.bytes()
            + self.draw_demand.bytes()
            + self.command_damage.bytes()
            + self.propagated_damage.bytes()
            + self.repaint_clears.bytes()
            + (self.frame.commands.capacity() * size_of::<damage::Command>()) as u64
            + (self.frame.command_sources.capacity() * size_of::<damage::CommandSource>()) as u64
            + self.anchor_scratch.heap_bytes()
            + (self.part_ranges.capacity() * std::mem::size_of::<present::ColorRange>()) as u64
            + self.raster_scratch.heap_bytes()
            + self
                .projective
                .values()
                .flatten()
                .map(|entry| entry.cpu_bytes(shared))
                .sum::<u64>()
            + self
                .layers
                .values()
                .map(|content| content.gpu_input_bytes(shared))
                .sum::<u64>()
    }

    #[cold]
    #[inline(never)]
    fn materialize_compact_for_partial_clear(&mut self) {
        if self.frame.passes.first().is_some_and(|pass| {
            pass.clear.is_some()
                && !self.draw_demand.pass(0).is_empty()
                && self.draw_demand.pass(0).pixel_area()
                    < u64::from(pass.region[2]) * u64::from(pass.region[3])
        }) {
            self.frame.materialize_compact_glyphs();
        }
    }

    fn classify_parts(
        &mut self,
        frame: &SurfaceFrame<'_>,
        layers: &mut FxHashMap<LayerId, ContentData>,
        images: &FxHashMap<u64, GpuImage>,
    ) {
        let previous = self.part_ranges.first().copied();
        content_range::parts(
            frame.tree,
            layers,
            images,
            &self.bindings,
            &self.plan,
            frame.clear,
            &mut self.part_ranges,
        );
        if let Some(sender) = &self.ranges {
            let range = self.part_ranges[0];
            if previous != Some(range) {
                let _ = sender.send(range);
            }
        }
    }

    /// Engine part `n`'s texture: `target` for part 0.
    fn part(&self, n: u32) -> (&wgpu::TextureView, &wgpu::Texture) {
        match n {
            0 => (&self.view, &self.target),
            n => {
                let (texture, view) = &self.parts[n as usize - 1];
                (view, texture)
            }
        }
    }

    /// The `BackdropGroupInfo` map lowering needs for this surface.
    /// `length_scale` is the current frame's display scale: capture planning
    /// runs ahead of encode, so each group filter hears it here rather than
    /// reusing the scale its last encode left behind.
    fn backdrop_info(
        &self,
        filters: &mut filter::Registry,
        length_scale: f32,
    ) -> FxHashMap<u64, BackdropGroupInfo> {
        self.backdrop_groups
            .iter()
            .map(|(g, state)| {
                (
                    *g,
                    BackdropGroupInfo {
                        filter: state.filter,
                        footprint: state.filter.map_or(
                            Some(filtrate_core::Footprint::ZERO),
                            |key| {
                                filters.set_length_scale(key, length_scale);
                                filters.footprint_bound(key)
                            },
                        ),
                        spec: state.spec,
                    },
                )
            })
            .collect()
    }

    /// Bytes held by the surface's shared backdrop staging textures.
    fn staging_bytes(&self) -> u64 {
        self.staging
            .iter()
            .flatten()
            .map(ScratchTarget::bytes)
            .sum()
    }

    /// Bytes held by this surface's backdrop captures, summed over all
    /// regions of all groups, pyramid levels included; the shared staging
    /// is counted by [`staging_bytes`](Self::staging_bytes).
    fn backdrop_bytes(&self) -> u64 {
        self.backdrop_groups
            .values()
            .map(BackdropGroupState::bytes)
            .sum()
    }

    /// Retained local images whose renderer-side inputs changed since
    /// they were realized: an animating filter, redrawn GPU content, an
    /// animated shader paint, or a new GPU content or external frame.
    fn stale_projective(
        &self,
        filters: &filter::Registry,
        shaders: &paint::Registry,
        producers: &FxHashMap<ProducerId, gpu_content::Producer>,
    ) -> FxHashSet<projective::LocalKey> {
        self.projective
            .iter()
            .flat_map(|(layer, entries)| entries.iter().map(move |e| (*layer, e)))
            .filter(|(_, e)| {
                e.deps.interop.is_some_and(|g| g != self.interop)
                    || e.deps.filters.iter().any(|f| filters.wants_redraw(*f))
                    || e.deps.images.iter().any(|image| match image {
                        lower::ImageSource::Content(id) => producers
                            .get(id)
                            .is_none_or(gpu_content::Producer::wants_redraw),
                        lower::ImageSource::Shader(key) => shaders.is_time_dependent(key),
                        _ => false,
                    })
            })
            .map(|(layer, e)| e.local_key(layer))
            .collect()
    }

    /// Whether a local image the latest frame composed went stale.
    fn projective_wants_redraw(
        &self,
        filters: &filter::Registry,
        shaders: &paint::Registry,
        producers: &FxHashMap<ProducerId, gpu_content::Producer>,
    ) -> bool {
        !self.composed.is_empty() && {
            let stale = self.stale_projective(filters, shaders, producers);
            self.composed.iter().any(|key| stale.contains(key))
        }
    }

    /// Bytes held by this surface's retained local images.
    fn projective_bytes(&self) -> u64 {
        self.projective
            .values()
            .flatten()
            .map(projective::Entry::bytes)
            .sum()
    }

    fn content_wants_redraw(
        &self,
        producers: &FxHashMap<ProducerId, gpu_content::Producer>,
    ) -> bool {
        self.content_redraw_rate(producers).is_some()
    }

    fn content_redraw_rate(
        &self,
        producers: &FxHashMap<ProducerId, gpu_content::Producer>,
    ) -> Option<FrameRate> {
        if self.bindings.is_empty() {
            return None;
        }
        combine_all(self.frame.content.iter().map(|(id, _)| {
            producers
                .get(id)
                .and_then(gpu_content::Producer::redraw_rate)
        }))
    }

    fn content_source_rate(
        &self,
        producers: &FxHashMap<ProducerId, gpu_content::Producer>,
    ) -> Option<FrameRate> {
        if self.bindings.is_empty() {
            return None;
        }
        combine_all(
            self.frame
                .content
                .iter()
                .map(|(id, _)| id)
                .chain(self.frame.external.iter())
                .map(|id| {
                    producers
                        .get(id)
                        .and_then(gpu_content::Producer::source_rate)
                }),
        )
    }

    /// Bytes held by this surface's textures.
    fn gpu_bytes(&self) -> u64 {
        let surface_bytes = u64::from(self.size.0) * u64::from(self.size.1) * 8;
        let scratch_bytes: u64 = self.scratch.values().map(ScratchTarget::bytes).sum();
        let backdrop_bytes: u64 = self
            .backdrop
            .iter()
            .flatten()
            .map(ScratchTarget::bytes)
            .sum();
        let shader_bytes = self
            .shader_textures
            .values()
            .map(|texture| texture.image.bytes() + 272)
            .sum::<u64>();
        surface_bytes * (1 + self.parts.len() as u64)
            + self
                .coverage_depth
                .as_ref()
                .map_or(0, CoverageDepth::resident_bytes)
            + scratch_bytes
            + backdrop_bytes
            + self.staging_bytes()
            + shader_bytes
            + self.projective_bytes()
            + self
                .static_layers
                .values()
                .filter_map(|entry| entry.capture.as_ref())
                .map(planes::static_layer::Capture::bytes)
                .sum::<u64>()
            + self.backdrop_bytes()
    }
}

/// The retained local image `key` names: the frame composes only images
/// it realized or found current, so a missing one is a lowering bug.
/// A reduced capture pass's resolve, prepared before its render pass: the
/// pipeline, the bind group reading its source, and — for a staged
/// resolve, which runs in a pass of its own after the draws — the
/// capture it writes.
struct ResolveDraw {
    pipeline: wgpu::RenderPipeline,
    bind: wgpu::BindGroup,
    /// The capture view and the region's size, for a staged resolve.
    staged: Option<(wgpu::TextureView, (u32, u32))>,
}

/// The view a capture's `copy_from` target is read through.
fn source_view(
    surf: &SurfaceState,
    target: Target,
    pass: usize,
) -> Result<&wgpu::TextureView, RenderError> {
    Ok(match target {
        Target::Plane(layer) => {
            &surf.static_layers[&layer]
                .capture
                .as_ref()
                .expect("allocated capture")
                .source
                .as_ref()
                .expect("capture source allocated before encode")
                .1
        }
        Target::Part(n) => surf.part(n).0,
        Target::Projected(key) => &projective_entry(&surf.projective, key).levels[0],
        Target::Scratch(_) => &surf.scratch[&surf.composition.scratch_slot(pass, target)].view,
        Target::Backdrop { group, .. } => {
            return Err(RenderError::Render(format!(
                "backdrop group {group} copies from a capture"
            )));
        }
    })
}

/// The format pass target `target` stores, which a capture copying it
/// takes too: the surface's for a part or a plane, the working format
/// for a projected image, the scratch format for a semantic isolation's
/// scratch. A capture never copies a capture.
fn stored_format(
    target: Target,
    surf: &SurfaceState,
    pass: usize,
) -> Result<wgpu::TextureFormat, RenderError> {
    match target {
        Target::Part(_) | Target::Plane(_) => Ok(surf.format),
        Target::Projected(key) => Ok(projective_entry(&surf.projective, key).texture.format()),
        Target::Scratch(_) => Ok(surf.scratch[&surf.composition.scratch_slot(pass, target)]
            .texture
            .format()),
        Target::Backdrop { group, .. } => Err(RenderError::Render(format!(
            "backdrop group {group} copies from a capture"
        ))),
    }
}

/// The blend backdrop slot of a pass drawing into `target`: the
/// [`format_slot`] of the target's format, since the copy keeps it. A
/// capture pass never blends against a backdrop copy.
fn blend_backdrop_slot(
    target: Target,
    surf: &SurfaceState,
    pass: usize,
) -> Result<usize, RenderError> {
    if matches!(target, Target::Backdrop { .. }) {
        return Err(RenderError::Render(
            "a blend backdrop copy on a capture pass".into(),
        ));
    }
    Ok(format_slot(stored_format(target, surf, pass)?))
}

/// Prepares pass `index`'s resolve when its capture is reduced: a direct
/// resolve reads `copy_from` inside the pass, a staged one reads the
/// staging texture after it.
fn prepare_resolve(
    device: &wgpu::Device,
    pipelines: &mut resolve::Pipelines,
    globals: &wgpu::Buffer,
    surf: &mut SurfaceState,
    index: usize,
) -> Result<Option<ResolveDraw>, RenderError> {
    let pass = &surf.frame.passes[index];
    let (Some(capture), Target::Backdrop { group, region }) = (pass.capture, pass.target) else {
        return Ok(None);
    };
    if capture.resolve.is_none() {
        return Ok(None);
    }
    let staged = resolve::staged(pass);
    let size = (pass.region[2], pass.region[3]);
    let state = &surf.backdrop_groups[&group];
    let target = &state.captures[region as usize].target;
    let pipeline = pipelines.pipeline(device, target.texture.format()).clone();
    let capture_view = target.view.clone();
    let bind = if staged {
        // A staged resolve reads the staging slot of its capture's
        // format; one bind beside the slot serves every staged resolve.
        let slot = format_slot(stored_format(capture.copy_from, surf, index)?);
        let staging = &surf.staging[slot]
            .as_ref()
            .expect("staging allocated before encode")
            .view;
        pipelines
            .bind(device, &mut surf.staging_bind[slot], globals, staging)
            .clone()
    } else {
        let source = source_view(surf, capture.copy_from, index)?.clone();
        let state = surf
            .backdrop_groups
            .get_mut(&group)
            .expect("looked up above");
        if state.resolves.len() <= region as usize {
            state.resolves.resize_with(region as usize + 1, || None);
        }
        pipelines
            .bind(
                device,
                &mut state.resolves[region as usize],
                globals,
                &source,
            )
            .clone()
    };
    Ok(Some(ResolveDraw {
        pipeline,
        bind,
        staged: staged.then_some((capture_view, size)),
    }))
}

fn projective_entry(
    entries: &FxHashMap<LayerId, Vec<projective::Entry>>,
    key: projective::LocalKey,
) -> &projective::Entry {
    entries
        .get(&key.layer)
        .and_then(|entries| entries.iter().find(|e| e.matches(key)))
        .expect("a composed local image is retained")
}

/// [`projective_entry`], mutably.
fn projective_entry_mut(
    entries: &mut FxHashMap<LayerId, Vec<projective::Entry>>,
    key: projective::LocalKey,
) -> &mut projective::Entry {
    entries
        .get_mut(&key.layer)
        .and_then(|entries| entries.iter_mut().find(|e| e.matches(key)))
        .expect("a composed local image is retained")
}

/// Drops the retained local images of `surf` that `dead` selects and
/// forgets them as composed.
fn retire_projective(
    surf: &mut SurfaceState,
    device: &wgpu::Device,
    reason: &'static str,
    dead: impl Fn(LayerId, &projective::Entry) -> bool,
) {
    let mut bytes = 0;
    let mut composed = false;
    for (layer, entries) in &mut surf.projective {
        entries.retain(|entry| {
            if !dead(*layer, entry) {
                return true;
            }
            bytes += entry.bytes();
            let key = entry.local_key(*layer);
            let before = surf.composed.len();
            surf.composed.retain(|k| *k != key);
            composed |= surf.composed.len() != before;
            false
        });
    }
    surf.projective.retain(|_, entries| !entries.is_empty());
    if bytes > 0 {
        diag::retire(
            device,
            diag::RetireArgs {
                label: "projective image",
                class: diag::Class::Target,
                bytes,
                used_in_latest_submit: composed,
                reason,
            },
        );
    }
}

/// The group-1 bind group key: `(source, blend backdrop slot, image,
/// mask texture)`.
type Bind1Key = (
    Option<lower::Source>,
    Option<usize>,
    Option<lower::ImageSource>,
    Option<u64>,
);

/// Drops the group-1 bind groups `reject` marks obsolete — unsubmitted
/// groups whose views keep a replaced texture's predecessor alive
/// (#169 A4) — and refreshes `binds1_stamp` so the survivors persist
/// past the next encode. Bind groups already consumed by a submitted
/// encoder are wgpu's to retain until that submission completes.
fn retire_binds1(
    surf: &mut SurfaceState,
    device: &wgpu::Device,
    images_gen: u64,
    mask_gen: u64,
    reason: &'static str,
    reject: impl Fn(&Bind1Key) -> bool,
) {
    let before = surf.binds1.len();
    surf.binds1.retain(|key, _| !reject(key));
    let dropped = before - surf.binds1.len();
    if dropped > 0 {
        diag::bind_groups_dropped(device, dropped as u64, reason);
    }
    surf.binds1_stamp = (surf.bind_gen, images_gen, mask_gen);
    for entry in surf.projective.values_mut().flatten() {
        entry.retire_binds((surf.bind_gen, mask_gen));
    }
}

impl SurfaceState {
    /// Drops every cached bind group of the surface: all the views they
    /// sample were just replaced or freed. The group-1 cache was counted
    /// by the caller; the direct-resolve drops report their own count.
    fn retire_binds(&mut self, device: &wgpu::Device) {
        self.binds1.clear();
        for entry in self.projective.values_mut().flatten() {
            entry.binds.clear();
        }
        self.drop_resolve_binds(device, "backdrop resolve");
    }

    /// Drops every backdrop group's cached direct-resolve binds: the views
    /// they read are all gone. Kept, a cached bind would retain its
    /// source's retired texture past the accounting that says it is freed.
    fn drop_resolve_binds(&mut self, device: &wgpu::Device, reason: &'static str) {
        let dropped = self
            .backdrop_groups
            .values()
            .flat_map(|group| group.resolves.iter())
            .flatten()
            .count() as u64;
        for group in self.backdrop_groups.values_mut() {
            group.resolves.clear();
        }
        if dropped > 0 {
            diag::bind_groups_dropped(device, dropped, reason);
        }
    }

    /// The `drop_resolve_binds` of one view: only the groups' entries
    /// built on `view` are dropped — the source the regenerated texture
    /// replaced.
    fn drop_resolve_binds_on(
        &mut self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
        reason: &'static str,
    ) {
        let mut dropped = 0u64;
        for group in self.backdrop_groups.values_mut() {
            for bind in &mut group.resolves {
                if bind.as_ref().is_some_and(|bind| bind.source() == view) {
                    *bind = None;
                    dropped += 1;
                }
            }
        }
        if dropped > 0 {
            diag::bind_groups_dropped(device, dropped, reason);
        }
    }
}

/// A registered backdrop effect shader. Registration builds only the
/// plain-variant `SrcOver` pipelines (one per distinct target format);
/// the plain module and the union-linked module text are stored so a
/// member composite's replace pipeline, and a union-field member's
/// pipelines, are built on their first use — lazily inside encode on
/// native targets, ahead of encode by `prepare_lazy_pipelines` on wasm.
struct BackdropShaderEntry {
    /// The plain-variant module, kept for its replace pipelines.
    plain_module: wgpu::ShaderModule,
    /// The union-shaped module text, validated at registration; the
    /// module is built on the first union use.
    union_source: std::sync::Arc<str>,
    /// Whether the shader reaches `backdrop_sample_blur`, which is
    /// defined only on a group whose pyramid is Gaussian.
    samples_blur: bool,
    /// The union-shaped module, built lazily with the first union slot.
    union_module: Option<wgpu::ShaderModule>,
    /// The plain-variant pipelines by `[replace][format slot]`: the
    /// source-over slots of the working and scratch formats built at
    /// registration, every other slot on first use.
    plain: [FormatCells<Option<wgpu::RenderPipeline>>; 2],
    /// The union-shaped pipelines by `[replace][format slot]` — built on
    /// first use.
    union: [FormatCells<Option<wgpu::RenderPipeline>>; 2],
}

struct ContentShaderEntry {
    module: wgpu::ShaderModule,
    pipelines: [FormatCells<Option<wgpu::RenderPipeline>>; 2],
}

#[cfg(unix)]
struct FastTsRecord {
    slot: u32,
    width: u32,
    height: u32,
    format: &'static str,
}

/// Thread-safe Metal shared event wrapper (`MTLSharedEvent` is explicitly
/// designed for cross-thread and cross-queue signaling).
#[cfg(target_vendor = "apple")]
struct SharedReleaseEvent(
    objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLSharedEvent>>,
);

// SAFETY: `MTLSharedEvent` is thread-safe per Apple's Metal specification;
// only one thread owns `GpuCore` at a time and `GpuCore` moves only at init
// adoption and teardown drop.
#[cfg(target_vendor = "apple")]
unsafe impl Send for SharedReleaseEvent {}

#[cfg(target_vendor = "apple")]
impl std::ops::Deref for SharedReleaseEvent {
    type Target = objc2::runtime::ProtocolObject<dyn objc2_metal::MTLSharedEvent>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A custom shader compiled on the background pool (`blocking::unblock`),
/// ready to install into [`GpuCore`] on the UI/main thread.
#[cfg(not(target_arch = "wasm32"))]
enum CompiledShader {
    Paint(u64, paint::Entry),
    Backdrop(u64, BackdropShaderEntry),
    Content(u64, ContentShaderEntry),
}

/// An in-flight background custom-shader compilation.
#[cfg(not(target_arch = "wasm32"))]
struct PendingShader {
    rx: std::sync::mpsc::Receiver<Result<CompiledShader, ResourceError>>,
    wakes: Arc<cherenkov::SurfaceWakes>,
    ready: Arc<AtomicBool>,
}

/// A submitted surface readback waiting for GPU completion and pixel decode.
#[cfg(not(target_arch = "wasm32"))]
pub struct PendingGpuReadback {
    device: wgpu::Device,
    queue: wgpu::Queue,
    tracker: Arc<SubmissionTracker>,
    wait_timeout: Duration,
    diag: Option<diag::Sink>,
    size: (u32, u32),
    format: wgpu::TextureFormat,
    storage: cherenkov::BlendSpace,
    bytes_per_row: u32,
    buf: wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    rx: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for PendingGpuReadback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingGpuReadback")
            .field("size", &self.size)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// Lazily initialized rayon worker pool for parallel geometry, glyph, and
/// tile-pipeline preparation. Validates the configured thread count eagerly at
/// engine init while deferring OS thread creation until a parallel batch
/// exceeds its inline threshold.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
pub struct PreparationPool {
    threads: std::num::NonZeroUsize,
    pool: std::sync::OnceLock<Option<rayon::ThreadPool>>,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
impl PreparationPool {
    const fn new(threads: std::num::NonZeroUsize) -> Self {
        Self {
            threads,
            pool: std::sync::OnceLock::new(),
        }
    }

    pub fn get(&self) -> Option<&rayon::ThreadPool> {
        if self.threads.get() <= 1 {
            return None;
        }
        self.pool
            .get_or_init(|| {
                match rayon::ThreadPoolBuilder::new()
                    .num_threads(self.threads.get())
                    .thread_name(|i| format!("cherenkov-geometry-{i}"))
                    .build()
                {
                    Ok(pool) => Some(pool),
                    Err(error) => {
                        tracing::warn!(%error, "could not spawn geometry worker pool; continuing inline");
                        None
                    }
                }
            })
            .as_ref()
    }
}

/// Deferred Vulkan tile-composition mirror: eligibility is probed once at
/// engine init, while the raw Vulkan layouts, cache, and lazy shader modules
/// materialize on the first planned tile epoch.
#[cfg(all(unix, not(target_vendor = "apple")))]
enum TileMirror {
    Declined(composite::vulkan::Declined),
    Pending(composite::vulkan::Eligible),
    Ready(Box<composite::vulkan::Mirror>),
}

#[cfg(all(unix, not(target_vendor = "apple")))]
impl TileMirror {
    const fn is_eligible(&self) -> bool {
        !matches!(self, Self::Declined(_))
    }

    const fn ordering(&self) -> Result<composite::plan::Ordering, &composite::vulkan::Declined> {
        match self {
            Self::Declined(declined) => Err(declined),
            Self::Pending(eligible) => Ok(eligible.ordering()),
            Self::Ready(mirror) => Ok(mirror.ordering()),
        }
    }

    fn ready(&self) -> Option<&composite::vulkan::Mirror> {
        match self {
            Self::Ready(mirror) => Some(mirror),
            Self::Declined(_) | Self::Pending(_) => None,
        }
    }

    fn ready_mut(&mut self) -> Option<&mut composite::vulkan::Mirror> {
        match self {
            Self::Ready(mirror) => Some(mirror),
            Self::Declined(_) | Self::Pending(_) => None,
        }
    }

    fn ensure_ready(
        &mut self,
        device: &wgpu::Device,
        adapter: &wgpu::Adapter,
        cache_path: Option<&std::path::Path>,
    ) -> Result<Option<&mut composite::vulkan::Mirror>, RenderError> {
        match self {
            Self::Declined(_) => Ok(None),
            Self::Pending(eligible) => {
                let eligible = *eligible;
                let mirror = composite::vulkan::Mirror::new(device, adapter, eligible, cache_path)
                    .map_err(|e| RenderError::Render(format!("tile composition: {e}")))?;
                *self = Self::Ready(Box::new(mirror));
                Ok(self.ready_mut())
            }
            Self::Ready(mirror) => Ok(Some(mirror)),
        }
    }
}

/// The transferable GPU state constructed by [`init`] (potentially on a
/// background thread) and dropped during teardown (on the blocking pool in
/// windowed hosts so queue waits and driver destroys never block the UI
/// thread).
pub struct GpuCore {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    preparation: PreparationPool,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    presenter: Option<present::Presenter>,
    /// The plane realization of every surface whose target exposes a
    /// system-compositor parent.
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "android", target_arch = "wasm32")),
        expect(
            clippy::zero_sized_map_values,
            reason = "no plane realization exists on this platform, so the map stays empty"
        )
    )]
    planes: FxHashMap<SurfaceId, planes::Platform>,
    /// The surfaces this frame admits to a plane-only refresh — cleared
    /// and refilled at the top of every render, so an admission can never
    /// outlive the frame that made it (#90).
    plane_only: Vec<SurfaceId>,
    /// Workspace a pose frame's plan check reuses, including the plan it
    /// rebuilds, so a steady pose allocates nothing.
    plan_scratch: planes::PlanScratch,
    next_plan: planes::Plan,
    /// The candidate map each promotion check or plan fills and reuses.
    candidates: FxHashMap<LayerId, planes::Candidate>,
    candidate_frames: FxHashMap<LayerId, (ExternalFrame, u64)>,
    /// The per-surface ready-candidate sets `ready_planes` fills for the
    /// frame's lowered batch — kept between renders so a plane prepare
    /// allocates nothing steady-state.
    ready_sets: Vec<FxHashSet<LayerId>>,
    /// The ready-candidate set `plane_only_frames` fills with the
    /// surface's current readiness — the filter the committed plan saw.
    ready: FxHashSet<LayerId>,
    /// How the fixed modules reach this device (`shaders.rs`): SPIR-V,
    /// metallib, or WGSL — decided once at init by the adapter backend.
    shader_delivery: shaders::ShaderDelivery,
    shaders: paint::Registry,
    #[cfg(not(target_arch = "wasm32"))]
    pending_shaders: FxHashMap<ResourceId, PendingShader>,
    /// The silhouette-morphology pipeline — `None` until a frame actually
    /// composes a shadow, so shadow-free engines pay nothing (#170).
    shadow_blur: Option<shadow::Blur>,
    /// The reduced-capture resolve pipelines — `None` until a frame
    /// resolves a backdrop group captured below device resolution.
    resolve: Option<resolve::Pipelines>,
    /// The capture pyramid reduce pipelines — `None` until a frame
    /// reduces a levelled capture.
    reduce: Option<reduce::Pipelines>,
    /// The filter space conversion pipelines — `None` until a frame
    /// filters an sRGB-encoded scope.
    space_convert: Option<space_convert::Pipelines>,
    last_frame: Option<Instant>,
    origin: Option<Instant>,
    /// The Vulkan tile executor's mirror of the engine's pipeline
    /// layout, descriptor sets and attachments (#2191, #2570).
    ///
    /// Declared before `device`/`queue` so `Mirror::drop` destroys its raw
    /// Vulkan objects before the `wgpu::Device` is released.
    ///
    /// The reason the device declined where it cannot run an epoch —
    /// it lacks local-read attachment access or lazily allocated memory
    /// — which is also what makes [`GpuRenderer::tile_limits`] decline
    /// to plan; the two answers come from this one field, so no frame
    /// can be planned for an executor that is not there.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    tile_mirror: TileMirror,
    #[cfg(target_vendor = "apple")]
    metal_fast: Option<metal_fast::MetalFastPass>,
    #[cfg(all(unix, not(target_vendor = "apple")))]
    vulkan_fast: Option<vulkan_fast::VulkanFastPass>,
    #[cfg(unix)]
    fast_ts: Option<FastTsRecord>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Core pipelines keyed by target format, blend mode and shader
    /// variant: `[format][replace][variant]` where the format index is
    /// the [`format_slot`] — when surface and scratch share a format,
    /// both draw through one slot, so identical
    /// pipelines are built once (#170). A `None` cell is created at first
    /// use — preparation is measured on the frame that needs it (#170 B3).
    /// `[format slot][replace][ShaderVariant]` — a fourth variant slot holds
    /// the union-field pipelines for backdrop-union members, a fifth the
    /// long-gradient pipelines, a sixth the cell-buffer pipelines of
    /// GPU-routed ranges (`DrawRange::module`) and a seventh the
    /// image-source pipelines. Slots 3, 5 and 6 are never built at init:
    /// their modules and pipelines are created on the first union or
    /// outer-band member, the first GPU-routed draw and the first image
    /// paint with source flags (on wasm, by `prepare_lazy_pipelines`
    /// before the frame that needs them).
    pipelines: FormatCells<[[Option<wgpu::RenderPipeline>; 13]; 2]>,
    /// `[format slot][module][opaque, partial]` coverage pipelines, same cell policy
    /// as the core set: the simple module's pair is built at init under
    /// `core_pipelines_eager()` on non-Vulkan backends (and always on wasm), else
    /// created at the first coverage pass (#170 B3, #49, #5798); the cell module's
    /// pair, which GPU-routed ranges draw with, at the first such range.
    coverage_pipelines: FormatCells<[[Option<wgpu::RenderPipeline>; 4]; 2]>,
    /// `[format slot][slot]` no-depth analytic painter pipelines:
    /// `0` general, `1` shadow, `2` rect-only (`PASS_GENERAL_SHAPE == 0`).
    painter_analytic_pipelines: FormatCells<[Option<wgpu::RenderPipeline>; 3]>,
    /// `[format slot]` register-light `Simple` `SrcOver` pipelines for passes
    /// with `PASS_GENERAL_SHAPE == 0`.
    painter_rect_pipelines: FormatCells<Option<wgpu::RenderPipeline>>,
    /// Lazy compact-glyph `wgpu` fallback resources (`glyph_fast.wgsl`).
    glyph_fast_layout0: Option<wgpu::BindGroupLayout>,
    glyph_fast_pipeline_layout: Option<wgpu::PipelineLayout>,
    glyph_fast_pipelines: FormatCells<Option<wgpu::RenderPipeline>>,
    glyph_fast_bind0: Option<wgpu::BindGroup>,
    /// The pipeline layout every core and backdrop pipeline shares.
    pipeline_layout: wgpu::PipelineLayout,
    #[cfg(target_vendor = "apple")]
    tile_executor: composite::metal::Executor,
    /// The configured pipeline cache, opened once for the whole set.
    pipeline_cache: PipelineCache,
    /// Registered backdrop effect shaders, by raw id — see
    /// [`BackdropShaderEntry`].
    backdrop_shaders: FxHashMap<u64, BackdropShaderEntry>,
    /// Registered content effect shaders, by raw id — see
    /// [`ContentShaderEntry`].
    content_shaders: FxHashMap<u64, ContentShaderEntry>,
    /// The demand-built engine modules by variant index — union, and
    /// image — each created on the first frame that draws a range of that
    /// variant (async preparation cannot run inside the synchronous
    /// encode loop, so the module materializes in
    /// `prepare_lazy_pipelines`).
    #[cfg(target_arch = "wasm32")]
    lazy_modules: FxHashMap<(usize, usize), shaders::EnginePrograms>,
    /// The configured isolation texture format.
    scratch_format: wgpu::TextureFormat,
    layout0: wgpu::BindGroupLayout,
    group1: Group1,
    globals: wgpu::Buffer,
    instances: FrameTable,
    stops: FrameTable,
    /// `image_storage::transfer_table`, group 0's `image_decode`.
    image_decode: wgpu::Buffer,
    /// `{0, 1, 2, 2, 1, 3}` — see `quad_index_buffer`.
    quad_indices: wgpu::Buffer,
    bind0: wgpu::BindGroup,
    /// The atlas generation `bind0` was built against.
    bound_atlas: u64,
    /// The buffer sizes `bind0` was built against.
    bound_instance_size: u64,
    /// The stop buffer size `bind0` was built against.
    bound_stop_size: u64,
    /// The globals buffer size `bind0` was built against.
    bound_globals_size: u64,
    /// Monotonic generation bumped whenever non-direct frame tables (`globals`,
    /// `instances`, `stops`) are reallocated or trimmed.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    frame_tables_gen: u64,
    /// The one-word stand-in `bind0` binds as the coverage arena until
    /// the GPU coverage route allocates the real one; `None` on storage-less
    /// devices where compute coverage never runs.
    arena_placeholder: Option<wgpu::Buffer>,
    /// The coverage arena generation `bind0` was built against.
    bound_arena_gen: u64,
    /// The frame's GPU coverage dispatch context (issue #2543).
    gpu_cov: gpu_cov::GpuCoverage,
    atlas: Atlas,
    /// Per-commit cell writes: the emptied container the last upload
    /// returned, refilled in place each frame (#2671).
    commit_writes: glyph::CellWrites,
    /// Per-surface pending origins, rebuilt in place each apply.
    pending_origins: Vec<PendingOrigin>,
    /// `(draw index, anchor instance)` of the surface's GPU draws,
    /// refilled in place each apply.
    gpu_draw_ranges: Vec<(u32, u32)>,
    /// Replay-pin slots, reused across evicting commits (#119).
    commit_touches: Vec<u32>,
    /// A dummy 1×1 view for unused group-1 slots.
    dummy_view: wgpu::TextureView,
    /// The texture `dummy_view` views.
    ///
    /// The Vulkan tile executor records natively, so every image its
    /// descriptor sets name has to be moved into the layout the native
    /// recording assumes — and a transition takes the texture, not the
    /// view (#2191).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    dummy: wgpu::Texture,
    /// Whether `dummy` has been initialized and transitioned into
    /// `SHADER_READ_ONLY_OPTIMAL` on Vulkan.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    dummy_state: FastPassState,
    /// A dummy 1×1 `u32` view for unused external-frame plane slots.
    dummy_uint_view: wgpu::TextureView,
    /// The external-frame group-1 layout, `None` until a surface first
    /// draws an external frame.
    ext_layout: Option<wgpu::BindGroupLayout>,
    /// `[format slot]` external pipelines — the same slot indexing as
    /// `pipelines`; `None` until external frames are used (#170: the
    /// working and scratch formats' prepared at `set_external_frame`
    /// registration, never at idle, a surface's own format at its first
    /// external draw).
    external_pipes: FormatCells<Option<wgpu::RenderPipeline>>,
    /// Shared Metal event and monotonic signal counter used to retire
    /// [`crate::interop::FrameRelease`] handles once GPU submissions sampling
    /// external frames finish on Apple (#2180), without requiring `device.poll`.
    #[cfg(target_vendor = "apple")]
    apple_release_event: Option<SharedReleaseEvent>,
    #[cfg(target_vendor = "apple")]
    apple_release_value: u64,
    /// The Vulkan native external-frame context (issue #166): descriptors,
    /// render passes and pipelines for multiplanar and external-format
    /// frames, built when the first native frame is registered (#170).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    native: Option<external::vulkan::Native>,
    /// Why the first `set_external_frame` failed to build the native
    /// context, so a later native-frame draw can report it.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    native_error: Option<String>,
    /// Serializes "stage queue waits → submit" so an unrelated submission
    /// cannot consume a staged producer semaphore wait (#166); shared with
    /// the plane realizations and the dma-buf pools, which submit with
    /// their own waits.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    submit_lock: std::sync::Arc<std::sync::Mutex<()>>,
    /// The bounded export pool behind every `DmabufTarget` surface —
    /// the Linux counterpart of `planes` (#1687). Empty on every other
    /// platform, where no exportable pool type exists.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::zero_sized_map_values,
            reason = "no export pool exists on this platform, so the map stays empty"
        )
    )]
    exports: FxHashMap<SurfaceId, ExportPool>,
    surfaces: FxHashMap<SurfaceId, Box<SurfaceState>>,
    /// Every live [`GpuProducer`](cherenkov::GpuProducer) by its
    /// `ProducerId`: renderer-scoped, shared by bindings on any surface.
    producers: FxHashMap<ProducerId, gpu_content::Producer>,
    /// Retired before its registration reached the stream: a handle
    /// created and dropped while the add was still queued sends its
    /// retirement through the producer's own queue, which can beat the
    /// add to this thread. The add skips a `ProducerId` found here.
    pending_retire: FxHashSet<ProducerId>,
    fonts: FxHashMap<u64, FontData>,
    /// Incremented whenever `fonts` is mutated; invalidates cached stream
    /// verification on layers whose picture content did not change.
    fonts_gen: u64,
    /// Registered text layouts, expanded to glyph runs in lowering.
    text_layouts: cherenkov::TextLayouts,
    /// Registered images.
    images: FxHashMap<u64, GpuImage>,
    bitmaps: FxHashMap<BitmapKey, GpuBitmap>,
    /// Bumped on every `images` insert/remove — every cached group-1
    /// bind group samples an image view, so an image change rebuilds them.
    images_gen: u64,
    /// Bumped on every image replacement: the one change to what a
    /// current local image read that arrives without a tree edit. Adding
    /// an image changes nothing drawn, and a removal only runs once no
    /// installed content draws the image (#199), so neither counts.
    image_replacements: u64,
    timestamps: bool,
    /// A pass's beginning sample is an encoder timestamp written just
    /// before the pass opens, not the pass's own beginning-of-pass write.
    /// Set wherever the device has `TIMESTAMP_QUERY_INSIDE_ENCODERS`
    /// (Vulkan): Mali executes the in-pass beginning sample at a point
    /// that moves against the pass's own work — before or after roughly
    /// 20 µs of it, frame to frame — so a bracket opened there measures
    /// one of two spans and a per-process p50 lands on whichever
    /// dominates (#2840). The encoder sample precedes the pass's barriers
    /// and work in command order.
    pass_start_on_encoder: bool,
    query_set: Option<wgpu::QuerySet>,
    /// First query of the active frame's independent range.
    query_base: u32,
    /// Free frame ranges: (set, first query, capacity). Sharing a set keeps
    /// many frames in flight without exhausting Metal's sample-buffer limit.
    query_pool: Vec<(wgpu::QuerySet, u32, u32)>,
    /// Frames still writing their pass-boundary samples on the GPU.
    pending_queries: VecDeque<PendingQueries>,
    /// Last draw submission of the current frame.
    frame_submission: Option<wgpu::SubmissionIndex>,
    /// Staging ring for the frame-wide instance, stop and globals uploads.
    uploads: upload::Uploads,
    /// Direct UMA primary-buffer ring on `IntegratedGpu` when
    /// `MAPPABLE_PRIMARY_BUFFERS` and storage buffers are available.
    #[cfg(not(target_arch = "wasm32"))]
    direct_uploads: Option<upload::DirectUploads>,
    /// Whether `self.instances`/`self.stops`/`self.globals`/`self.bind0` match
    /// the current `direct_uploads` ring slot. Deferred on steady single-pass
    /// `metal_fast`/`vulkan_fast` frames to skip 4 `wgpu` `Arc` clones/drops.
    #[cfg(not(target_arch = "wasm32"))]
    direct_bindings_synced: bool,
    query_buffer: Option<wgpu::Buffer>,
    /// Readback buffers recycled between frames; a frame's resolve owns
    /// one until its samples are read.
    query_staging: Vec<upload::TimestampBuffer>,
    /// Recycled completion/readiness flags for `PendingQueries` and
    /// `PendingTimestamps` so steady frames perform zero `Arc` allocations.
    ready_flags: Vec<Arc<AtomicU8>>,
    /// Reusable per-frame lowering scratch buffers to avoid per-frame heap
    /// allocations on steady rendering.
    inputs_scratch: Vec<projective::Inputs>,
    pending_scratch: Vec<Box<SurfaceState>>,
    results_scratch: Vec<Result<Lowered, RenderError>>,
    /// Capacity of one frame's query range; pass `i` writes `base + 2i`
    /// at its start and `base + 2i + 1` at its end. GPU time runs from the
    /// first pass's start to the last pass's end: pass boundaries are the
    /// one timestamp position every backend with `TIMESTAMP_QUERY`
    /// supports (Metal on Apple GPUs samples only at stage boundaries);
    /// see `pass_start_on_encoder` for where a pass starts on Vulkan.
    query_capacity: u32,
    /// Frames whose timestamp resolve was submitted but whose staging
    /// buffer is not mapped yet — read on a later call, in order.
    pending_timestamps: VecDeque<PendingTimestamps>,
    /// Resolved timings retained until `finish_timings`.
    timings: Vec<FrameTiming>,
    /// Passes encoded this frame, for the per-pass report.
    frame_pass_count: u32,
    /// `(name, width, height, format)` of each encoded pass this frame.
    pass_meta: Vec<PassMeta>,
    /// Window of every native GPU wait and the deadline of every browser
    /// wait; see [`GpuConfig::wait_timeout`].
    wait_timeout: Duration,
    /// How long the coverage generation scratch outlives the last frame
    /// that needed it; see [`GpuConfig::scratch_idle`].
    scratch_idle: Duration,
    /// The queue's retirement frontier; every native wait reads it between
    /// windows to tell a slow queue (still retiring) from a wedged one.
    tracker: Arc<SubmissionTracker>,
    max_texture: u32,
    /// The allocation-event diagnostic sink (issue #169); `None` in
    /// timed runs.
    diag: Option<diag::Sink>,
    /// Kept so registered-effect pipelines use the same pipeline cache.
    config: GpuConfig,
    /// The projective composite and mip pipelines (#84), `None` until a
    /// frame first composes a projective layer.
    projective: Option<projective::Pipelines>,
    /// Counts rendered frames; the projective cache's recency clock.
    frame_count: u64,
}

#[cfg(not(target_arch = "wasm32"))]
const _: fn() = || {
    const fn assert_send<T: Send>() {}
    assert_send::<GpuCore>();
    assert_send::<PendingGpuReadback>();
};

/// Main-thread GPU renderer: wraps the transferable [`GpuCore`] alongside
/// `!Send` filter state (`filtrate` effects and shared pipeline cache).
pub struct GpuRenderer {
    filters: filter::Registry,
    /// The filter pipelines every registered effect on this device shares.
    filter_pipelines: std::rc::Rc<filtrate::PipelineCache>,
    core: GpuCore,
}

impl GpuRenderer {
    /// Adopts a prepared [`GpuCore`] onto the owning UI/main thread.
    #[must_use]
    pub fn adopt(core: GpuCore) -> Self {
        let filter_pipelines = std::rc::Rc::new(filtrate::PipelineCache::with_driver_cache(
            core.pipeline_cache.handle.clone(),
        ));
        Self {
            filters: filter::Registry::default(),
            filter_pipelines,
            core,
        }
    }

    pub fn add_filter(&mut self, id: cherenkov::FilterId, source: Box<dyn filter::Source>) {
        self.filters.add(filter::FilterKey::Layer(id.raw()), source);
    }

    pub fn remove_filter(&mut self, id: cherenkov::FilterId) {
        self.filters.remove(filter::FilterKey::Layer(id.raw()));
    }

    pub fn add_backdrop_group(
        &mut self,
        surface: SurfaceId,
        id: cherenkov::BackdropId,
        source: Option<Box<dyn filter::Source>>,
        spec: cherenkov::BackdropSpec,
    ) {
        let Some(surf) = self.core.surfaces.get_mut(&surface) else {
            return;
        };
        let filter = source.map(|source| {
            let key = filter::FilterKey::Backdrop {
                surface: surface.raw(),
                group: id.raw(),
            };
            self.filters.add(key, source);
            key
        });
        surf.backdrop_groups.insert(
            id.raw(),
            BackdropGroupState {
                filter,
                spec,
                captures: Vec::new(),
                resolves: Vec::new(),
            },
        );
    }

    pub fn remove_backdrop_group(&mut self, surface: SurfaceId, id: cherenkov::BackdropId) {
        let core = &mut self.core;
        let Some(surf) = core.surfaces.get_mut(&surface) else {
            return;
        };
        if let Some(state) = surf.backdrop_groups.remove(&id.raw()) {
            if !state.captures.is_empty() {
                surf.bind_gen += 1;
                retire_binds1(
                    surf,
                    &core.device,
                    core.images_gen,
                    core.atlas.mask_texture_generation(),
                    "backdrop group removed",
                    |key| matches!(key.0, Some(Source::Backdrop { group, .. }) if group == id.raw()),
                );
            }
            if let Some(key) = state.filter {
                self.release_backdrop_chain(key, "backdrop group removed");
            }
        }
    }

    /// Unregisters a backdrop group's capture chain and retires its targets.
    fn release_backdrop_chain(&mut self, key: filter::FilterKey, reason: &'static str) {
        let bytes = self.filters.remove(key);
        if bytes > 0 {
            diag::retire(
                &self.core.device,
                diag::RetireArgs {
                    label: "filter targets",
                    class: diag::Class::Target,
                    bytes,
                    used_in_latest_submit: true,
                    reason,
                },
            );
        }
    }

    /// Validates a user shader paint on the caller thread.
    pub(crate) fn validate_shader(source: &cherenkov::ShaderSource) -> Result<(), ResourceError> {
        paint::validate(source)
    }

    /// Validates a backdrop effect shader on the caller thread: the stock
    /// module with the user's `backdrop_effect` parses and validates.
    pub(crate) fn validate_backdrop_shader(
        source: &cherenkov::BackdropShaderSource,
    ) -> Result<(), ResourceError> {
        // The member may draw under a union: both module shapes validate.
        shaders::validate_wgsl(&backdrop_effect_text(&source.source, false))?;
        shaders::validate_wgsl(&backdrop_effect_text(&source.source, true)).map(drop)
    }

    /// Validates a content effect shader on the caller thread against both
    /// the standalone content contract (enforcing GPU/CPU parity) and the
    /// engine module.
    pub(crate) fn validate_content_shader(
        source: &cherenkov::ContentShaderSource,
    ) -> Result<(), ResourceError> {
        shaders::validate_wgsl(&content_module(&source.source))?;
        shaders::validate_wgsl(&content_effect_text(&source.source)).map(drop)
    }
}

impl std::ops::Deref for GpuRenderer {
    type Target = GpuCore;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl std::ops::DerefMut for GpuRenderer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl std::fmt::Debug for GpuCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuCore")
            .field("instance", &self.instance)
            .field("adapter", &self.adapter)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for GpuRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuRenderer")
            .field("instance", &self.core.instance)
            .field("adapter", &self.core.adapter)
            .finish_non_exhaustive()
    }
}

/// The renderer-wide resources a surface's lowering reads.
#[derive(Clone, Copy)]
struct GlyphResources<'a> {
    atlas: &'a Atlas,
    fonts: &'a FxHashMap<u64, FontData>,
    fonts_gen: u64,
    /// The registered text layouts a `Command::Text` expands to.
    text: &'a cherenkov::TextLayouts,
    images: &'a FxHashMap<u64, GpuImage>,
    bitmaps: &'a FxHashMap<BitmapKey, GpuBitmap>,
    /// The producers' current frames by id — every binding samples the
    /// one its producer holds. The producers themselves stay on the
    /// render thread: a rendered producer's content is `!Sync`.
    producers: &'a FxHashMap<ProducerId, &'a external::Slot>,
    /// The engine's device, asked what a picture image will commit before
    /// the picture share admits it.
    device: &'a wgpu::Device,
}

/// Cell origins and raster resolutions produced by one deferred raster.
enum PendingOrigin {
    /// A glyph's single origin and optional shelf.
    Glyph((u32, u32), Option<u32>),
    /// An admitted path whose cells and shelves remain pinned in the atlas.
    Path(u64),
    /// A clip mask's cell origin.
    Mask([f32; 2]),
    /// A GPU-routed path: its compute record index (issue #2543).
    Gpu(u32),
    /// A COLR cache insert; no instance patch.
    None,
}

fn timestamp_staging_from(
    device: &wgpu::Device,
    query_capacity: u32,
    query_staging: &mut Vec<upload::TimestampBuffer>,
    direct_resolve: bool,
) -> upload::TimestampBuffer {
    let size = u64::from(query_capacity) * 8;
    query_staging.retain(|buffer| buffer.size() >= size);
    query_staging.pop().unwrap_or_else(|| {
        diag::create(device, "timestamp staging", size);
        upload::TimestampBuffer::new(device, size, direct_resolve)
    })
}

/// A frame owns its query range until its samples have been resolved and read.
/// Resolving is encoded only after the draw completion callback fires: on
/// newer Apple GPUs an earlier Metal blit resolve can see incomplete end
/// samples even with an explicit GPU fence or event.
struct PendingQueries {
    frame: FrameId,
    submission: Option<wgpu::SubmissionIndex>,
    query_set: wgpu::QuerySet,
    base: u32,
    capacity: u32,
    count: u32,
    meta: Vec<PassMeta>,
    complete: Arc<AtomicU8>,
}

/// One frame's slice inside a batched timestamp resolve submission.
struct PendingTimestampSlice {
    /// Samples remain owned by this frame until the resolve copy completes.
    query_set: wgpu::QuerySet,
    query_base: u32,
    query_capacity: u32,
    /// The frame these queries measure.
    frame: FrameId,
    /// Starting query index inside the batch's `staging` buffer.
    dst_offset: u32,
    /// Queries resolved for this frame: `2 * passes`.
    count: u32,
    /// Pass metadata for the per-pass report.
    meta: Vec<PassMeta>,
}

/// One batched timestamp resolve submission awaiting GPU completion.
///
/// Completed frames' queries are resolved together in a single command buffer
/// so ordinary frames pay neither a separate blit submission nor a trailing
/// `resolve_query_set` stall before completion. The query ranges cannot be
/// reused until this readback completes.
struct PendingTimestamps {
    /// The submission carrying the batched resolves into `staging`.
    submission: Option<wgpu::SubmissionIndex>,
    staging: upload::TimestampBuffer,
    /// Total queries resolved across all slices in this batch.
    total_queries: u32,
    /// Per-frame slices in chronological order.
    slices: Vec<PendingTimestampSlice>,
    /// Whether `map_async` (or completion callback for persistent staging) was requested.
    map_requested: bool,
    /// Set by the map/completion callback: 1 once the copy is readable, 2 on a
    /// failed map.
    ready: Arc<AtomicU8>,
}

impl PendingTimestamps {
    /// Requests the map of `staging`; the callback records the outcome
    /// in `ready`. No-op for persistently mapped UMA buffers (already tracked
    /// by submission completion).
    fn request_map(&mut self) {
        if self.map_requested || self.staging.is_persistent() {
            self.map_requested = true;
            return;
        }
        let flag = Arc::clone(&self.ready);
        self.staging
            .buffer()
            .slice(..u64::from(self.total_queries) * 8)
            .map_async(wgpu::MapMode::Read, move |result| {
                flag.store(u8::from(result.is_err()) + 1, Ordering::Relaxed);
            });
        self.map_requested = true;
    }
}

/// One encoded pass's report metadata.
struct PassMeta {
    name: std::borrow::Cow<'static, str>,
    width: u32,
    height: u32,
    format: &'static str,
}

/// Recreates a frame-wide buffer at `size` bytes. Its contents need not
/// survive: every dirty surface's slice is copied in from the upload ring
/// at the start of the frame's first submission, after all growth.
fn grow_buffer(
    device: &wgpu::Device,
    label: &'static str,
    old: &wgpu::Buffer,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    tracing::debug!(label, from = old.size(), to = size, "buffer grown");
    let new = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    });
    diag::grow(
        device,
        label,
        diag::Class::for_label(label),
        old.size(),
        size,
        0,
        false,
    );
    new
}

/// Reports `phase` to the configured [`GpuConfig::creation_probe`]; the
/// probe returning `true` aborts creation — the #170 ledger's ablation
/// stop.
fn fire_probe(
    config: &GpuConfig,
    phase: CreationPhase,
    adapter: Option<&wgpu::Adapter>,
    device: Option<&wgpu::Device>,
) -> Result<(), EngineError> {
    let Some(probe) = &config.creation_probe else {
        return Ok(());
    };
    if probe.fire(&CreationPoint {
        phase,
        adapter,
        device,
    }) {
        return Err(EngineError::Backend(format!(
            "creation probe stopped after {phase:?}"
        )));
    }
    Ok(())
}

/// Creates an adapter plus device. Fails when no adapter allows the target
/// format's required usages.
#[cfg(not(target_arch = "wasm32"))]
fn create_device(
    config: &GpuConfig,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue), EngineError> {
    if let Some(shared) = &config.device {
        if !shared
            .device
            .features()
            .contains(wgpu::Features::SHADER_F16)
        {
            return Err(EngineError::Backend(
                "the shared device lacks SHADER_F16".into(),
            ));
        }
        return Ok((
            shared.instance.clone(),
            shared.adapter.clone(),
            shared.device.clone(),
            shared.queue.clone(),
        ));
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: config.backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    fire_probe(config, CreationPhase::Instance, None, None)?;
    let adapters = pollster::block_on(instance.enumerate_adapters(config.backends));
    let adapter = adapters
        .into_iter()
        .find(|a| {
            a.get_texture_format_features(WORKING_FORMAT)
                .allowed_usages
                .contains(TARGET_USAGES)
        })
        .ok_or_else(|| EngineError::Backend("no adapter".into()))?;
    fire_probe(config, CreationPhase::Adapter, Some(&adapter), None)?;
    let supported = adapter.features();
    let info = adapter.get_info();
    tracing::info!(
        name = %info.name,
        backend = ?info.backend,
        device_type = ?info.device_type,
        driver = %info.driver,
        driver_info = %info.driver_info,
        timestamp_query = supported.contains(wgpu::Features::TIMESTAMP_QUERY),
        timestamps_inside_encoders =
            supported.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
        timestamps_inside_passes = supported.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES),
        "adapter"
    );
    tracing::debug!(limits = ?adapter.limits(), "adapter limits");
    // The float32 features are what an `Rgba32Float` offscreen surface
    // needs; a device without them rejects that surface by name.
    let mut required = wgpu::Features::SHADER_F16
        | supported
            & (image_storage::COMPRESSION_FEATURES
                | wgpu::Features::INDIRECT_FIRST_INSTANCE
                | float32_target_features());
    // The fixed engine shaders are precompiled (#57, #2726): Vulkan loads
    // SPIR-V, Metal a metallib and DX12 DXIL through the passthrough API;
    // wgpu-hal advertises the feature unconditionally on all three.
    if matches!(
        info.backend,
        wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12
    ) && supported.contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        required |= wgpu::Features::PASSTHROUGH_SHADERS;
    }
    // Pass-boundary timestamps are all Metal is asked for: Apple GPUs
    // advertise `TIMESTAMP_QUERY_INSIDE_ENCODERS` but sample only at
    // stage boundaries, so an encoder-level `write_timestamp` goes through
    // a dummy blit encoder that wgpu itself documents as unreliable.
    // Vulkan is asked for both, because the tile executor records its
    // epoch in a native command buffer that is no wgpu pass: the only
    // place its bracket can go is the encoder, where Vulkan's
    // `vkCmdWriteTimestamp` is exact (#2191). Every render pass starts on
    // an encoder sample there too (`pass_start_on_encoder`, #2840). Every
    // wgpu Vulkan adapter with `TIMESTAMP_QUERY` has it, so it is
    // required, not probed.
    if config.timestamps && supported.contains(wgpu::Features::TIMESTAMP_QUERY) {
        required |= wgpu::Features::TIMESTAMP_QUERY;
        if info.backend == wgpu::Backend::Vulkan {
            required |= wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        }
    }
    // Share compilation within this engine even without a persistent cache.
    if supported.contains(wgpu::Features::PIPELINE_CACHE) {
        required |= wgpu::Features::PIPELINE_CACHE;
    }
    // On unified-memory integrated GPUs (Apple Silicon Metal, mobile Vulkan),
    // map primary frame buffers directly so frames skip staging copies and
    // transfer barriers.
    if info.device_type == wgpu::DeviceType::IntegratedGpu
        && supported.contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
    {
        required |= wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
    }
    let limits = wgpu::Limits::default().or_worse_values_from(&adapter.limits());
    // On Vulkan, device creation is where external-memory, semaphore and
    // YCbCr capabilities are enabled — the `open_with_callback` hook adds
    // the extensions/features wgpu does not request, preserving every
    // requirement wgpu does (#166). A non-Vulkan adapter falls through to
    // `request_device` unchanged.
    let descriptor = wgpu::DeviceDescriptor {
        label: Some("cherenkov-gpu"),
        required_features: required,
        required_limits: limits,
        default_queue: wgpu::QueueDescriptor::default(),
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: crate::interop::memory_hints(info.backend),
        trace: wgpu::Trace::Off,
    };
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if info.backend == wgpu::Backend::Vulkan {
        let (device, queue) = create_vulkan_device(&adapter, &descriptor)?;
        fire_probe(config, CreationPhase::Device, Some(&adapter), Some(&device))?;
        tracing::info!(features = ?device.features(), "device");
        return Ok((instance, adapter, device, queue));
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&descriptor))
        .map_err(|e| EngineError::Backend(format!("{e}")))?;
    fire_probe(config, CreationPhase::Device, Some(&adapter), Some(&device))?;
    tracing::info!(features = ?device.features(), "device");
    Ok((instance, adapter, device, queue))
}

/// Opens the Vulkan device with the engine's tile and external-frame features.
///
/// On an import-capable Android adapter, `DeviceRequirements::add_to` supplies
/// the YCbCr feature even if the driver omits the promoted extension name.
/// Otherwise the engine requests conversion independently of buffer import.
#[cfg(all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")))]
fn open_vulkan_hal(
    hal_adapter: &wgpu::hal::vulkan::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
    #[cfg(target_os = "android")] import: Option<&mut DeviceRequirements>,
) -> Result<wgpu::hal::OpenDevice<wgpu::hal::vulkan::Api>, wgpu::hal::DeviceError> {
    use external::vulkan;
    let caps = hal_adapter.physical_device_capabilities();
    let supported = |name: &core::ffi::CStr| caps.supports_extension(name);
    // SAFETY: the instance owns the physical device this adapter wraps,
    // and both outlive `hal_adapter`'s borrow.
    let mut tile = unsafe {
        composite::vulkan::Request::probe(
            hal_adapter.shared_instance().raw_instance(),
            hal_adapter.raw_physical_device(),
            supported,
        )
    };
    let mut extensions: Vec<&'static core::ffi::CStr> = vulkan::extra_device_extensions()
        .into_iter()
        .filter(|ext| supported(ext))
        .collect();
    extensions.extend(tile.extensions(supported));
    #[cfg(target_os = "android")]
    let has_import = import.is_some();
    #[cfg(not(target_os = "android"))]
    let has_import = false;
    // The YCbCr conversion feature is keyed to its extension's presence —
    // never chained twice: `import`'s `add_to` owns it on Android, but an
    // Android device without the import requirements keeps the chain when
    // it still supports conversion.
    #[cfg(not(target_os = "android"))]
    let ycbcr = supported(ash::khr::sampler_ycbcr_conversion::NAME);
    #[cfg(target_os = "android")]
    let ycbcr = !has_import
        && supported(ash::khr::sampler_ycbcr_conversion::NAME)
        && supports_ycbcr(hal_adapter);
    // `create_info.p_next` points at these structs until `vkCreateDevice`
    // runs inside `open_with_callback`; the `FnOnce` callback is dropped
    // before that call, so they are boxed in this scope instead of being
    // captured by the closure.
    let mut ycbcr_features = Box::new(
        ash::vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
            .sampler_ycbcr_conversion(true),
    );
    // SAFETY: the chain lives in this scope, which outlives the
    // `vkCreateDevice` call below. Its tail is null because the create
    // info the callback sees carries no `p_next` yet: wgpu's own
    // `add_to_device_create` runs after the callback and links its
    // structures ahead of whatever the callback left, so nothing wgpu
    // asked for is dropped.
    let tile_chain = unsafe { tile.chain(core::ptr::null()) };
    let access = tile.access();
    let head = if ycbcr {
        ycbcr_features.p_next = tile_chain.unwrap_or(core::ptr::null()).cast_mut();
        core::ptr::from_ref(&*ycbcr_features).cast::<core::ffi::c_void>()
    } else {
        tile_chain.unwrap_or(core::ptr::null())
    };
    let callback: Option<Box<wgpu::hal::vulkan::CreateDeviceCallback<'_>>> =
        if !head.is_null() || !extensions.is_empty() || has_import {
            Some(Box::new(
                move |args: wgpu::hal::vulkan::CreateDeviceCallbackArgs<'_, '_, '_>| {
                    for ext in &extensions {
                        if !args.extensions.contains(ext) {
                            args.extensions.push(ext);
                        }
                    }
                    args.create_info.p_next = head;
                    #[cfg(target_os = "android")]
                    if let Some(requirements) = import {
                        // `add_to` prepends the import's YCbCr feature
                        // struct ahead of the tile chain just assigned.
                        let mut args = args;
                        requirements.add_to(&mut args);
                    }
                },
            ))
        } else {
            None
        };
    let hints = descriptor.memory_hints.clone();
    tracing::info!(?access, "vulkan on-chip composition");
    // SAFETY: `callback` pins the feature chains in this scope, which
    // outlive the `vkCreateDevice` call inside `open_with_callback` (the
    // `FnOnce` runs there, not later); `import` borrows the caller's
    // `DeviceRequirements`, which outlives it too.
    unsafe {
        hal_adapter.open_with_callback(
            descriptor.required_features,
            &descriptor.required_limits,
            &hints,
            callback,
        )
    }
}

/// Whether `adapter`'s physical device has the `samplerYcbcrConversion`
/// feature — the second half of the Android non-import check: the
/// extension's listing does not promise the feature bit.
#[cfg(target_os = "android")]
fn supports_ycbcr(adapter: &wgpu::hal::vulkan::Adapter) -> bool {
    let mut ycbcr = ash::vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
    let mut features = ash::vk::PhysicalDeviceFeatures2::default().push_next(&mut ycbcr);
    // SAFETY: the instance and physical device come from the live hal
    // adapter guard, so they are valid and belong together; `features`
    // points at the live chain of out structs above.
    unsafe {
        adapter
            .shared_instance()
            .raw_instance()
            .get_physical_device_features2(adapter.raw_physical_device(), &mut features);
    }
    ycbcr.sampler_ycbcr_conversion == ash::vk::TRUE
}

/// `create_device`'s Vulkan branch (issue #166): opens the device through
/// `open_with_callback` so the external-frame extensions and the YCbCr
/// sampler-conversion feature bit are enabled at creation — first import
/// would be too late — then hands the opened device back through
/// `create_device_from_hal` with wgpu's requirements intact.
///
/// The on-chip composition capabilities (issue #2191) are enabled here
/// for the same reason: `as_hal` cannot turn on an extension after
/// `vkCreateDevice`, so a device that was not opened through this path
/// composes portably for the rest of its life. Every host that shares a
/// device with the engine therefore opens it here —
/// [`crate::interop::open_vulkan_device`] is this function.
#[cfg(all(
    unix,
    not(target_vendor = "apple"),
    not(target_arch = "wasm32"),
    not(target_os = "android")
))]
pub fn create_vulkan_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), EngineError> {
    // SAFETY: `adapter` is the engine's own wgpu adapter; `as_hal`
    // borrows it for this scope and reports `None` off-Vulkan.
    let Some(hal_adapter) = (unsafe { adapter.as_hal::<wgpu::hal::vulkan::Api>() }) else {
        return Err(EngineError::Backend("adapter is not Vulkan".into()));
    };
    let opened = open_vulkan_hal(&hal_adapter, descriptor)
        .map_err(|e| EngineError::Backend(format!("vulkan device creation: {e}")))?;
    drop(hal_adapter);
    // SAFETY: `opened` came from `hal_adapter.open_with_callback` on
    // this same adapter just above — the pairing contract.
    let (device, queue) =
        unsafe { adapter.create_device_from_hal::<wgpu::hal::vulkan::Api>(opened, descriptor) }
            .map_err(|e| EngineError::Backend(format!("vulkan device from hal: {e}")))?;
    Ok((device, queue))
}

/// Android's `create_vulkan_device`: `try_open_android_vulkan_device`'s
/// adapter check and typed errors, repackaged into `EngineError`.
#[cfg(target_os = "android")]
pub fn create_vulkan_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), EngineError> {
    try_open_android_vulkan_device(adapter, descriptor)
        .map_err(|e| EngineError::Backend(format!("vulkan device creation: {e}")))?
        .ok_or_else(|| EngineError::Backend("adapter is not Vulkan".into()))
}

/// Opens `adapter`'s Vulkan device so it can import `AHardwareBuffer`s —
/// `create_vulkan_device`'s Android path, exported through
/// [`crate::interop`] for hosts that open the shared device themselves
/// (`waterui_graphics`' `request_device`; water-rs/waterui#3042).
///
/// `Ok(None)` only when `adapter` is not a Vulkan adapter. When the
/// adapter cannot provide `wgpu_external_frame`'s [`DeviceRequirements`]
/// — Vulkan 1.1, the import extensions, `samplerYcbcrConversion` — the
/// device still opens with the engine's own request and a later import
/// fails fast on it. `descriptor` asks for nothing the adapter lacks:
/// `check_android_descriptor` verifies features and limits before
/// Vulkan runs, and `TEXTURE_FORMAT_NV12` joins the request when the
/// adapter offers it, aliasing defined-format YCbCr buffers as NV12.
///
/// # Errors
/// [`DeviceRequestError`] when `descriptor` asks for features or limits
/// the adapter lacks, or the device cannot be created.
#[cfg(target_os = "android")]
pub fn try_open_android_vulkan_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<Option<(wgpu::Device, wgpu::Queue)>, DeviceRequestError> {
    // Read what the descriptor check and the NV12 alias need before the
    // `as_hal` guard: neither may reenter the adapter while it is held.
    let adapter_features = adapter.features();
    let adapter_limits = adapter.limits();
    // SAFETY: `adapter` is the engine's own wgpu adapter; `as_hal`
    // borrows it for this scope and reports `None` off-Vulkan.
    let Some(hal_adapter) = (unsafe { adapter.as_hal::<wgpu::hal::vulkan::Api>() }) else {
        return Ok(None);
    };
    let mut import = match DeviceRequirements::new(&hal_adapter) {
        Ok(requirements) => Some(requirements),
        Err(reason) => {
            tracing::info!(%reason, "opening Vulkan without AHardwareBuffer import");
            None
        }
    };
    let mut descriptor = descriptor.clone();
    if import.is_some() {
        descriptor.required_features |= adapter_features & wgpu::Features::TEXTURE_FORMAT_NV12;
    }
    check_android_descriptor(&descriptor, adapter_features, &adapter_limits)?;
    let opened = open_vulkan_hal(&hal_adapter, &descriptor, import.as_mut())
        .map_err(DeviceRequestError::Open)?;
    drop(hal_adapter);
    // SAFETY: `opened` came from `hal_adapter`'s `open_with_callback` on
    // this same adapter just above — the pairing contract — and
    // `descriptor` asks only what `check_android_descriptor` verified.
    let pair =
        unsafe { adapter.create_device_from_hal::<wgpu::hal::vulkan::Api>(opened, &descriptor) }?;
    Ok(Some(pair))
}

/// The feature/limit validation `Adapter::request_device` performs,
/// re-stated for the `open_with_callback` path that bypasses it — the
/// same rules `wgpu_external_frame`'s `check_descriptor` carries.
#[cfg(target_os = "android")]
fn check_android_descriptor(
    descriptor: &wgpu::DeviceDescriptor<'_>,
    features: wgpu::Features,
    limits: &wgpu::Limits,
) -> Result<(), DeviceRequestError> {
    let unsupported = descriptor.required_features - features;
    if !unsupported.is_empty() {
        return Err(DeviceRequestError::UnsupportedFeatures(unsupported));
    }
    let experimental = descriptor
        .required_features
        .intersection(wgpu::Features::all_experimental_mask());
    if !experimental.is_empty() && !descriptor.experimental_features.is_enabled() {
        return Err(DeviceRequestError::ExperimentalFeaturesNotEnabled(
            experimental,
        ));
    }
    let mut exceeded = None;
    descriptor.required_limits.check_limits_with_fail_fn(
        limits,
        true,
        |name, requested, allowed| {
            exceeded.get_or_insert(DeviceRequestError::LimitExceeded {
                name,
                requested,
                allowed,
            });
        },
    );
    exceeded.map_or(Ok(()), Err)
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::interop::SharedDevice {
    /// Creates the adapter and device the GPU engine would use for `config`.
    ///
    /// Pass the result back through [`GpuConfig::device`] to drive the engine
    /// with this exact device.
    ///
    /// # Errors
    /// [`EngineError`] when no adapter allows the target format or device
    /// creation fails.
    pub fn create(config: &GpuConfig) -> Result<Self, EngineError> {
        let (instance, adapter, device, queue) = create_device(config)?;
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(
    clippy::future_not_send,
    reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
)]
impl crate::interop::SharedDevice {
    /// As the native [`SharedDevice::create`](Self::create), awaited on
    /// wasm32 so the JS thread is not blocked.
    ///
    /// # Errors
    /// [`EngineError`] when no adapter allows the target format or device
    /// creation fails.
    pub async fn create(config: &GpuConfig) -> Result<Self, EngineError> {
        let (instance, adapter, device, queue) = create_device(config).await?;
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }
}

#[cfg(target_arch = "wasm32")]
#[allow(
    clippy::future_not_send,
    reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
)]
async fn create_device(
    config: &GpuConfig,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue), EngineError> {
    if let Some(shared) = &config.device {
        // On the browser target, WebGL2 (and WebGPU adapters without
        // `shader-f16`) lack `SHADER_F16`; `ShaderDelivery::engine_programs`
        // selects the full-precision `ENGINE_F32` variants automatically.
        return Ok((
            shared.instance.clone(),
            shared.adapter.clone(),
            shared.device.clone(),
            shared.queue.clone(),
        ));
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: config.backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    fire_probe(config, CreationPhase::Instance, None, None)?;
    let adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: config.power_preference,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
            compatible_surface: None,
        })
        .await
        .map_err(|error| EngineError::Backend(error.to_string()))?;
    if !adapter
        .get_texture_format_features(WORKING_FORMAT)
        .allowed_usages
        .contains(TARGET_USAGES)
    {
        return Err(EngineError::Backend(
            "adapter cannot render the working-space format".into(),
        ));
    }
    fire_probe(config, CreationPhase::Adapter, Some(&adapter), None)?;
    let supported = adapter.features();
    let info = adapter.get_info();
    tracing::info!(
        name = %info.name,
        backend = ?info.backend,
        device_type = ?info.device_type,
        driver = %info.driver,
        driver_info = %info.driver_info,
        timestamp_query = supported.contains(wgpu::Features::TIMESTAMP_QUERY),
        timestamps_inside_encoders =
            supported.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
        timestamps_inside_passes = supported.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES),
        "adapter"
    );
    tracing::debug!(limits = ?adapter.limits(), "adapter limits");
    // The float32 features are what an `Rgba32Float` offscreen surface
    // needs; a device without them rejects that surface by name. On wasm32,
    // `SHADER_F16` is requested when the adapter advertises it (WebGL2 never
    // does, and `ShaderDelivery::engine_programs` falls back to `ENGINE_F32`).
    let mut required = supported
        & (wgpu::Features::SHADER_F16
            | image_storage::COMPRESSION_FEATURES
            | wgpu::Features::INDIRECT_FIRST_INSTANCE
            | float32_target_features());
    // Pass-boundary timestamps are all Metal is asked for: Apple GPUs
    // advertise `TIMESTAMP_QUERY_INSIDE_ENCODERS` but sample only at
    // stage boundaries, so an encoder-level `write_timestamp` goes through
    // a dummy blit encoder that wgpu itself documents as unreliable.
    // Vulkan is asked for both, because the tile executor records its
    // epoch in a native command buffer that is no wgpu pass: the only
    // place its bracket can go is the encoder, where Vulkan's
    // `vkCmdWriteTimestamp` is exact (#2191). Every render pass starts on
    // an encoder sample there too (`pass_start_on_encoder`, #2840). Every
    // wgpu Vulkan adapter with `TIMESTAMP_QUERY` has it, so it is
    // required, not probed.
    if config.timestamps && supported.contains(wgpu::Features::TIMESTAMP_QUERY) {
        required |= wgpu::Features::TIMESTAMP_QUERY;
        if info.backend == wgpu::Backend::Vulkan {
            required |= wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        }
    }
    if config.pipeline_cache.is_some() && supported.contains(wgpu::Features::PIPELINE_CACHE) {
        required |= wgpu::Features::PIPELINE_CACHE;
    }
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("cherenkov-gpu"),
            required_features: required,
            // Clamp the portable defaults to what the adapter reports:
            // iOS Metal offers 15 inter-stage varyings (60 components)
            // where `Limits::default` asks for 16.
            required_limits: wgpu::Limits::default().or_worse_values_from(&adapter.limits()),
            default_queue: wgpu::QueueDescriptor::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: crate::interop::memory_hints(info.backend),
            trace: wgpu::Trace::Off,
        })
        .await
        .map_err(|e| EngineError::Backend(format!("{e}")))?;
    fire_probe(config, CreationPhase::Device, Some(&adapter), Some(&device))?;
    tracing::info!(features = ?device.features(), "device");
    Ok((instance, adapter, device, queue))
}

/// Maps a layout-table entry to the wgpu descriptor. The same table feeds
/// `build.rs`'s slot assignment, so a precompiled shader cannot drift from
/// the layout built here.
pub fn layout_entries(entries: &[bindings::Entry]) -> Vec<wgpu::BindGroupLayoutEntry> {
    entries
        .iter()
        .map(|entry| {
            let mut visibility = wgpu::ShaderStages::NONE;
            if entry.stages & bindings::VERTEX != 0 {
                visibility |= wgpu::ShaderStages::VERTEX;
            }
            if entry.stages & bindings::FRAGMENT != 0 {
                visibility |= wgpu::ShaderStages::FRAGMENT;
            }
            if entry.stages & bindings::COMPUTE != 0 {
                visibility |= wgpu::ShaderStages::COMPUTE;
            }
            wgpu::BindGroupLayoutEntry {
                binding: entry.binding,
                visibility,
                ty: match entry.kind {
                    bindings::Kind::Uniform => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: entry.dynamic_offset,
                        min_binding_size: wgpu::BufferSize::new(entry.min_size),
                    },
                    bindings::Kind::StorageRead => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: entry.dynamic_offset,
                        min_binding_size: wgpu::BufferSize::new(entry.min_size),
                    },
                    bindings::Kind::Storage => wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: entry.dynamic_offset,
                        min_binding_size: wgpu::BufferSize::new(entry.min_size),
                    },
                    bindings::Kind::Texture { filterable } => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    bindings::Kind::TextureUint => wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    bindings::Kind::Sampler => {
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
                    }
                },
                count: None,
            }
        })
        .collect()
}

/// Width in 16-byte texels of `FrameTable::Texture` (matches the `& 1023u`
/// and `>> 10u` addressing in `no_storage_tables.wgsl`, well below WebGL2's
/// 2048 minimum `max_texture_dimension_2d`).
const DATA_TEX_WIDTH: u32 = 1024;
/// Bytes per row of a `DATA_TEX_WIDTH`-wide `Rgba32Uint` texture (`1024 * 16`
/// = 16 KiB, a multiple of `COPY_BYTES_PER_ROW_ALIGNMENT = 256`).
const DATA_TEX_ROW_BYTES: u64 = DATA_TEX_WIDTH as u64 * 16;

/// How frame-wide read-only tables (`instances`, `stops`) live on the GPU.
///
/// Devices with storage buffers use storage buffers directly; storage-less
/// devices (WebGL2) pack the same 16-byte-aligned records into `Rgba32Uint`
/// 2D textures sampled through `textureLoad`.
enum FrameTable {
    Storage(wgpu::Buffer),
    Texture {
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        capacity: u64,
    },
}

impl FrameTable {
    fn new(device: &wgpu::Device, label: &str, min_bytes: u64, use_storage: bool) -> Self {
        if use_storage {
            return Self::Storage(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: min_bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        let height = u32::try_from(min_bytes.div_ceil(DATA_TEX_ROW_BYTES).max(1))
            .expect("frame table height fits u32")
            .min(max_dim);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: DATA_TEX_WIDTH,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self::Texture {
            texture,
            view,
            capacity: u64::from(height) * DATA_TEX_ROW_BYTES,
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::Storage(buffer) => buffer.size(),
            Self::Texture { capacity, .. } => *capacity,
        }
    }

    fn ensure_capacity(&mut self, device: &wgpu::Device, label: &'static str, needed: u64) {
        if needed <= self.size() {
            return;
        }
        let target = needed.next_power_of_two();
        match self {
            Self::Storage(buffer) => {
                *buffer = grow_buffer(
                    device,
                    label,
                    buffer,
                    target,
                    wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                );
            }
            Self::Texture { capacity, .. } => {
                let old = *capacity;
                let grown = Self::new(device, label, target, false);
                diag::grow(
                    device,
                    label,
                    diag::Class::Buffer,
                    old,
                    grown.size(),
                    0,
                    false,
                );
                *self = grown;
            }
        }
    }

    fn binding_resource(&self) -> wgpu::BindingResource<'_> {
        match self {
            Self::Storage(buffer) => buffer.as_entire_binding(),
            Self::Texture { view, .. } => wgpu::BindingResource::TextureView(view),
        }
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn storage_buffer(&self) -> &wgpu::Buffer {
        match self {
            Self::Storage(buffer) => buffer,
            Self::Texture { .. } => {
                unreachable!("native Vulkan execution requires storage buffers")
            }
        }
    }

    const fn is_storage(&self) -> bool {
        matches!(self, Self::Storage(_))
    }

    fn copy_from_staging(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        staging: &wgpu::Buffer,
        src: u64,
        dst: u64,
        size: u64,
    ) {
        match self {
            Self::Storage(buffer) => {
                encoder.copy_buffer_to_buffer(staging, src, buffer, dst, size);
            }
            Self::Texture { .. } => {
                unreachable!("texture-backed frame tables upload via write_texture")
            }
        }
    }

    /// Uploads a 16-byte-aligned slice into a texture-backed table starting at
    /// linear byte offset `dst`.
    fn write_texture(&self, queue: &wgpu::Queue, dst: u64, data: &[u8]) {
        let Self::Texture { texture, .. } = self else {
            return;
        };
        if data.is_empty() {
            return;
        }
        debug_assert_eq!(dst % 16, 0, "table offset must be 16-byte aligned");
        debug_assert_eq!(
            data.len() % 16,
            0,
            "table upload size must be 16-byte aligned"
        );
        let mut cur_dst = dst;
        let mut rem = data;
        let row_rem = cur_dst % DATA_TEX_ROW_BYTES;
        if row_rem != 0 && !rem.is_empty() {
            let take = usize::try_from((DATA_TEX_ROW_BYTES - row_rem).min(rem.len() as u64))
                .expect("partial row fits usize");
            let x = u32::try_from(row_rem / 16).expect("x fits u32");
            let y = u32::try_from(cur_dst / DATA_TEX_ROW_BYTES).expect("y fits u32");
            let width = u32::try_from(take / 16).expect("width fits u32");
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &rem[..take],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 16),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            cur_dst += take as u64;
            rem = &rem[take..];
        }
        let full_rows = (rem.len() as u64) / DATA_TEX_ROW_BYTES;
        if full_rows > 0 {
            let take =
                usize::try_from(full_rows * DATA_TEX_ROW_BYTES).expect("full rows fit usize");
            let y = u32::try_from(cur_dst / DATA_TEX_ROW_BYTES).expect("y fits u32");
            let height = u32::try_from(full_rows).expect("height fits u32");
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &rem[..take],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(
                        u32::try_from(DATA_TEX_ROW_BYTES).expect("row bytes fits u32"),
                    ),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width: DATA_TEX_WIDTH,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            cur_dst += take as u64;
            rem = &rem[take..];
        }
        if !rem.is_empty() {
            let y = u32::try_from(cur_dst / DATA_TEX_ROW_BYTES).expect("y fits u32");
            let width = u32::try_from(rem.len() / 16).expect("width fits u32");
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                rem,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 16),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

/// The bind group layouts: group 0 is engine data, group 1 the texture a
/// composite samples.
fn create_layouts(device: &wgpu::Device, use_storage: bool) -> (wgpu::BindGroupLayout, Group1) {
    let group0 = if use_storage {
        bindings::ENGINE_GROUP0
    } else {
        bindings::ENGINE_GROUP0_NO_STORAGE
    };
    let layout0 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("engine data"),
        entries: &layout_entries(group0),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("source texture"),
        // 0: composite source, 1: blend backdrop, 2: image paint,
        // 3: clip mask texture, 4: the linear sampler.
        entries: &layout_entries(bindings::ENGINE_GROUP1),
    });
    // Linear magnification and minification, nearest mipmap,
    // clamp-to-edge: what the hardware bilinear fetches of
    // `backdrop_sample_blur` need.
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("engine linear sampling"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..wgpu::SamplerDescriptor::default()
    });
    (layout0, Group1 { layout, sampler })
}

/// What a group-1 bind group is built from (`ENGINE_GROUP1`): its layout
/// and the sampler bound at binding 4.
struct Group1 {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

/// Resolves the image the canonical draw recorded.
fn image_view<'a>(
    source: &lower::ImageSource,
    images: &'a FxHashMap<u64, GpuImage>,
    bitmaps: &'a FxHashMap<BitmapKey, GpuBitmap>,
    shaders: &'a FxHashMap<std::sync::Arc<paint::Key>, paint::Texture>,
) -> &'a wgpu::TextureView {
    match source {
        lower::ImageSource::Registered(id) => {
            &images
                .get(id)
                .unwrap_or_else(|| panic!("a lowered range samples unregistered image {id}"))
                .view
        }
        lower::ImageSource::Bitmap(key) => &bitmaps.get(key).expect("prepared bitmap").image.view,
        lower::ImageSource::Shader(key) => &shaders[key].image.view,
        lower::ImageSource::Content(_) => {
            unreachable!("producer ranges bind the external pipeline")
        }
    }
}

/// The texture behind the view [`image_view`] returns, for the paths
/// that must transition the resource rather than bind it.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn image_texture<'a>(
    source: &lower::ImageSource,
    images: &'a FxHashMap<u64, GpuImage>,
    bitmaps: &'a FxHashMap<BitmapKey, GpuBitmap>,
    shaders: &'a FxHashMap<std::sync::Arc<paint::Key>, paint::Texture>,
) -> &'a wgpu::Texture {
    match source {
        lower::ImageSource::Registered(id) => {
            &images
                .get(id)
                .unwrap_or_else(|| panic!("a lowered range samples unregistered image {id}"))
                .texture
        }
        lower::ImageSource::Bitmap(key) => {
            &bitmaps.get(key).expect("prepared bitmap").image.texture
        }
        lower::ImageSource::Shader(key) => &shaders[key].image.texture,
        lower::ImageSource::Content(_) => {
            unreachable!("producer ranges bind the external pipeline")
        }
    }
}

/// Builds a group-1 bind group; `None` binds the dummy view.
fn make_bind1(
    device: &wgpu::Device,
    group1: &Group1,
    dummy: &wgpu::TextureView,
    source: Option<&wgpu::TextureView>,
    backdrop: Option<&wgpu::TextureView>,
    image: Option<&wgpu::TextureView>,
    mask: Option<&wgpu::TextureView>,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("source texture"),
        layout: &group1.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(source.unwrap_or(dummy)),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(backdrop.unwrap_or(dummy)),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(image.unwrap_or(dummy)),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(mask.unwrap_or(dummy)),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(&group1.sampler),
            },
        ],
    })
}

/// The placeholder coverage arena bound until the GPU coverage
/// route first sizes its buffer (issues #2543, #3081).
fn arena_placeholder(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("coverage arena"),
        size: 4,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// The buffers of the engine bind group (`ENGINE_GROUP0`).
#[derive(Clone, Copy)]
struct EngineBuffers<'a> {
    globals: &'a wgpu::Buffer,
    instances: &'a FrameTable,
    stops: &'a FrameTable,
    arena: Option<&'a wgpu::Buffer>,
    image_decode: &'a wgpu::Buffer,
}

fn make_bind0(
    device: &wgpu::Device,
    layout0: &wgpu::BindGroupLayout,
    buffers: &EngineBuffers<'_>,
    atlas: &Atlas,
) -> wgpu::BindGroup {
    let EngineBuffers {
        globals,
        instances,
        stops,
        arena,
        image_decode,
    } = *buffers;
    let mut entries = Vec::with_capacity(6);
    entries.push(wgpu::BindGroupEntry {
        binding: 0,
        // One Globals window; the dynamic offset selects
        // the pass's slot inside the buffer.
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: globals,
            offset: 0,
            size: wgpu::BufferSize::new(std::mem::size_of::<instance::Globals>() as u64),
        }),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: 1,
        resource: instances.binding_resource(),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: 2,
        resource: stops.binding_resource(),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: 3,
        resource: wgpu::BindingResource::TextureView(atlas.view()),
    });
    if let Some(arena) = arena {
        entries.push(wgpu::BindGroupEntry {
            binding: 4,
            resource: arena.as_entire_binding(),
        });
    }
    entries.push(wgpu::BindGroupEntry {
        binding: bindings::IMAGE_DECODE_BINDING,
        resource: image_decode.as_entire_binding(),
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("engine data"),
        layout: layout0,
        entries: &entries,
    })
}

/// Finishes `encoder` into a command buffer and replaces it with a fresh
/// one: wgpu forbids mixing its encoding API with raw `as_hal_mut` access
/// on a single encoder, so native work is spliced between finished wgpu
/// buffers inside the one ordered submission.
#[cfg(unix)]
fn split_encoder(encoder: &mut wgpu::CommandEncoder, device: &wgpu::Device) -> wgpu::CommandBuffer {
    std::mem::replace(
        encoder,
        device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        }),
    )
    .finish()
}

/// `view`'s `VkImageView`.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn raw_vk_view(view: &wgpu::TextureView) -> ash::vk::ImageView {
    // SAFETY: `view` is a live wgpu view on the Vulkan backend —
    // asserted by `expect` — borrowed for this scope.
    let hal = unsafe { view.as_hal::<wgpu::hal::vulkan::Api>() };
    // SAFETY: `hal` is the view's own hal object, live above.
    unsafe { hal.expect("vulkan").raw_handle() }
}

/// `texture`'s `VkImage`.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn raw_vk_image(texture: &wgpu::Texture) -> ash::vk::Image {
    // SAFETY: `texture` is a live wgpu texture on the Vulkan backend —
    // asserted by `expect` — borrowed for this scope.
    let hal = unsafe { texture.as_hal::<wgpu::hal::vulkan::Api>() };
    // SAFETY: `hal` is the texture's own hal object, live above.
    unsafe { hal.expect("vulkan").raw_handle() }
}

/// `buffer`'s `VkBuffer`.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn raw_vk_buffer(buffer: &wgpu::Buffer) -> ash::vk::Buffer {
    // SAFETY: `buffer` is a live wgpu buffer on the Vulkan backend —
    // asserted by `expect` — borrowed for this scope.
    let hal = unsafe { buffer.as_hal::<wgpu::hal::vulkan::Api>() };
    // SAFETY: `hal` is the buffer's own hal object, live above.
    unsafe { hal.expect("vulkan").raw_handle() }
}

/// `format` as its `vk::Format`, queried through the hal adapter.
#[cfg(all(unix, not(target_vendor = "apple")))]
impl GpuRenderer {}

/// The closed pipeline set: instanced-quad pipelines from `shader.wgsl`,
/// specialised per fragment variant.
const fn variant_index(variant: ShaderVariant) -> usize {
    match variant {
        ShaderVariant::Simple => 0,
        ShaderVariant::Shadow => 1,
        ShaderVariant::Full => 2,
        ShaderVariant::Union => 3,
        ShaderVariant::LongGradient => 4,
        ShaderVariant::Cell => 5,
        ShaderVariant::CellSimple => 9,
        ShaderVariant::CellGlyph => 10,
        ShaderVariant::CellFull => 11,
        ShaderVariant::Image => 6,
        ShaderVariant::Glyph => 7,
        ShaderVariant::Composite => 8,
        ShaderVariant::Gradient => 12,
    }
}

/// The core slots built at init — every variant but Union and Image,
/// which materialize lazily (native `core_pipeline` demand cells) or in
/// `prepare_lazy_pipelines` (wasm). The list drives both the module
/// creation and the pipeline fill, zipped so a slot never indexes the
/// modules array.
const EAGER_CORE_VARIANTS: [usize; 4] = [0, 1, 2, 4];

/// #170's measured pipeline policy (`CoreEager`): on non-Vulkan backends the
/// deduplicated core set is built at creation, while Vulkan builds core
/// pipelines lazily on first use so idle engines and `vulkan_fast` frames do
/// not retain ~35-40 MiB of Mali/Vulkan compiler arenas or an unused wgpu
/// `Simple` pipeline (#5798). wasm is always eager — it has no demand call site
/// at all, since its pipeline creation is async and cannot run inside the
/// synchronous encode loop.
#[cfg(not(target_arch = "wasm32"))]
const fn core_pipelines_eager() -> bool {
    true
}

/// The pipeline layout every core and backdrop pipeline shares, over
/// bind groups 0 and 1 — one object serves the whole set (#170).
fn create_pipeline_layout(
    device: &wgpu::Device,
    layout0: &wgpu::BindGroupLayout,
    layout1: &wgpu::BindGroupLayout,
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("cherenkov"),
        bind_group_layouts: &[Some(layout0), Some(layout1)],
        immediate_size: 0,
    })
}

/// One cache shared by the eager pipeline set. A configured path retains
/// the existing persistent cache; otherwise native init drops the temporary
/// compilation cache before returning the engine.
fn open_pipeline_cache(device: &wgpu::Device, config: &GpuConfig) -> Option<wgpu::PipelineCache> {
    if !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return None;
    }
    let data = config
        .pipeline_cache
        .as_ref()
        .and_then(|path| std::fs::read(path).ok());
    // SAFETY: `data` is either a blob previously produced by wgpu or
    // absent; `fallback: true` keeps us off the unsafe fallback path.
    Some(unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: Some("cherenkov"),
            data: data.as_deref(),
            fallback: true,
        })
    })
}

/// Shared compilation cache and its existing persistence destination.
#[derive(Clone, Debug, Default)]
struct PipelineCache {
    handle: Option<wgpu::PipelineCache>,
    path: Option<std::path::PathBuf>,
}

impl PipelineCache {
    fn new(handle: Option<&wgpu::PipelineCache>, config: &GpuConfig) -> Self {
        Self {
            handle: handle.cloned(),
            path: config.pipeline_cache.clone(),
        }
    }

    fn persist(&self) {
        persist_cache_file(self.handle.as_ref(), self.path.as_deref());
    }
}

/// Persists the pipeline cache to its configured path, best effort:
/// future runs start closer to warm; a failed write only means the next
/// start recompiles.
fn persist_pipeline_cache(cache: Option<&wgpu::PipelineCache>, config: &GpuConfig) {
    persist_cache_file(cache, config.pipeline_cache.as_deref());
}

fn persist_cache_file(cache: Option<&wgpu::PipelineCache>, path: Option<&std::path::Path>) {
    if let (Some(cache), Some(path)) = (cache, path)
        && let Some(data) = cache.get_data()
        && let Err(error) = write_pipeline_cache(path, &data)
    {
        tracing::debug!(?path, %error, "could not persist pipeline cache");
    }
}

fn write_pipeline_cache(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, data)
}

/// The closed pipeline set: one instanced-quad pipeline from `shader.wgsl`
/// on the shared pipeline layout.
#[cfg(not(target_arch = "wasm32"))]
fn create_pipeline(
    device: &wgpu::Device,
    config: &GpuConfig,
    layout: &wgpu::PipelineLayout,
    cache: Option<&wgpu::PipelineCache>,
    program: &shaders::RenderProgram,
    format: wgpu::TextureFormat,
    mode: CoveragePass,
) -> Result<wgpu::RenderPipeline, EngineError> {
    let pipeline = compile_pipeline(device, layout, cache, program, format, mode)?;
    persist_pipeline_cache(cache, config);
    Ok(pipeline)
}

#[cfg(not(target_arch = "wasm32"))]
fn compile_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    cache: Option<&wgpu::PipelineCache>,
    program: &shaders::RenderProgram,
    format: wgpu::TextureFormat,
    mode: CoveragePass,
) -> Result<wgpu::RenderPipeline, EngineError> {
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("cherenkov"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &program.vertex,
            entry_point: Some(program.vertex_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &program.fragment,
            entry_point: Some(program.fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: mode.blend(),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: mode.topology(),
            cull_mode: None,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: mode.depth(),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    });
    if let Some(error) = pollster::block_on(error_scope.pop()) {
        return Err(EngineError::Backend(format!("{error}")));
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    purge_android_allocator();
    Ok(pipeline)
}

#[cfg(target_arch = "wasm32")]
#[allow(
    clippy::future_not_send,
    reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
)]
async fn create_pipeline(
    device: &wgpu::Device,
    config: &GpuConfig,
    layout: &wgpu::PipelineLayout,
    cache: Option<&wgpu::PipelineCache>,
    program: &shaders::RenderProgram,
    format: wgpu::TextureFormat,
    mode: CoveragePass,
) -> Result<wgpu::RenderPipeline, EngineError> {
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("cherenkov"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &program.vertex,
            entry_point: Some(program.vertex_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &program.fragment,
            entry_point: Some(program.fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: mode.blend(),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: mode.topology(),
            cull_mode: None,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: mode.depth(),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    });
    if let Some(error) = error_scope.pop().await {
        return Err(EngineError::Backend(format!("{error}")));
    }
    persist_pipeline_cache(cache, config);
    Ok(pipeline)
}

/// The objects a demand-created core pipeline needs — field-borrowed out
/// of `GpuRenderer` so the encode loop's surface borrow composes.
struct PipelineFactory<'a> {
    device: &'a wgpu::Device,
    config: &'a GpuConfig,
    layout: &'a wgpu::PipelineLayout,
    cache: Option<&'a wgpu::PipelineCache>,
    delivery: shaders::ShaderDelivery,
}

impl PipelineFactory<'_> {
    /// Creates the `(format, mode, variant)` core or coverage pipeline
    /// on demand: the shader module is built and released around the
    /// call — modules are not retained once pipelines exist (#170).
    #[cfg(not(target_arch = "wasm32"))]
    fn create(
        &self,
        format: wgpu::TextureFormat,
        mode: CoveragePass,
        variant: ShaderVariant,
    ) -> Result<wgpu::RenderPipeline, RenderError> {
        let module = self
            .delivery
            .engine_programs(self.device, variant_index(variant), format);
        create_pipeline(
            self.device,
            self.config,
            self.layout,
            self.cache,
            &module[mode.program()],
            format,
            mode,
        )
        .map_err(|error| RenderError::Render(format!("core pipeline: {error}")))
    }

    /// wasm always prepares the core set eagerly: its pipeline creation
    /// is async and cannot run inside the synchronous encode loop.
    #[cfg(target_arch = "wasm32")]
    fn create(
        &self,
        format: wgpu::TextureFormat,
        mode: CoveragePass,
        variant: ShaderVariant,
    ) -> Result<wgpu::RenderPipeline, RenderError> {
        let _ = (
            self.device,
            self.config,
            self.layout,
            self.cache,
            self.delivery,
            format,
            mode,
            variant,
        );
        Err(RenderError::Render(
            "a core pipeline was not prepared at init".into(),
        ))
    }
}

/// The core pipeline for `(format, replace, variant)` — the
/// [`format_slot`] index shares pipelines across surfaces and scratch
/// layers whose formats coincide, and an empty cell is created at first
/// use so preparation lands inside the frame that needs it (#170).
fn core_pipeline<'m>(
    pipelines: &'m mut FormatCells<[[Option<wgpu::RenderPipeline>; 13]; 2]>,
    factory: &PipelineFactory<'_>,
    format: wgpu::TextureFormat,
    replace: bool,
    variant: ShaderVariant,
) -> Result<&'m wgpu::RenderPipeline, RenderError> {
    let cell = &mut pipelines[format_slot(format)][usize::from(replace)][variant_index(variant)];
    if cell.is_none() {
        *cell = Some(factory.create(format, CoveragePass::Painter(replace), variant)?);
    }
    Ok(cell.as_ref().expect("core pipeline ready"))
}

/// The `[opaque, partial]` coverage pipeline for a surface target in
/// `format` — the same cell policy as `core_pipeline`: an empty cell is
/// created at the first coverage pass that needs it (#170 B3, #49).
fn coverage_pipeline<'m>(
    pipelines: &'m mut FormatCells<[[Option<wgpu::RenderPipeline>; 4]; 2]>,
    factory: &PipelineFactory<'_>,
    format: wgpu::TextureFormat,
    phase: CoveragePhase,
    gpu: bool,
) -> Result<&'m wgpu::RenderPipeline, RenderError> {
    let cell = &mut pipelines[format_slot(format)][usize::from(gpu)][phase as usize];
    if cell.is_none() {
        let variant = if gpu {
            ShaderVariant::Cell
        } else if matches!(phase, CoveragePhase::PartialShadow) {
            ShaderVariant::Shadow
        } else {
            ShaderVariant::Simple
        };
        *cell = Some(factory.create(format, CoveragePass::Coverage(phase), variant)?);
    }
    Ok(cell.as_ref().expect("coverage pipeline ready"))
}

const fn painter_analytic_slot(has_shadow: bool, rect_only: bool) -> usize {
    if has_shadow {
        1
    } else if rect_only {
        2
    } else {
        0
    }
}

fn painter_analytic_pipeline<'m>(
    pipelines: &'m mut FormatCells<[Option<wgpu::RenderPipeline>; 3]>,
    factory: &PipelineFactory<'_>,
    format: wgpu::TextureFormat,
    has_shadow: bool,
    rect_only: bool,
) -> Result<&'m wgpu::RenderPipeline, RenderError> {
    let slot = painter_analytic_slot(has_shadow, rect_only);
    let cell = &mut pipelines[format_slot(format)][slot];
    if cell.is_none() {
        let variant = if has_shadow {
            ShaderVariant::Shadow
        } else {
            ShaderVariant::Simple
        };
        let mode = if !has_shadow && rect_only {
            CoveragePass::PainterAnalyticRect
        } else {
            CoveragePass::PainterAnalytic
        };
        *cell = Some(factory.create(format, mode, variant)?);
    }
    Ok(cell.as_ref().expect("painter analytic pipeline ready"))
}

fn painter_rect_pipeline<'m>(
    pipelines: &'m mut FormatCells<Option<wgpu::RenderPipeline>>,
    factory: &PipelineFactory<'_>,
    format: wgpu::TextureFormat,
) -> Result<&'m wgpu::RenderPipeline, RenderError> {
    let cell = &mut pipelines[format_slot(format)];
    if cell.is_none() {
        *cell = Some(factory.create(format, CoveragePass::PainterRect, ShaderVariant::Simple)?);
    }
    Ok(cell.as_ref().expect("painter rect pipeline ready"))
}

/// One instanced-quad pipeline from `external.wgsl` for `format`:
/// source-over only — an external frame composites like any image.
fn create_external_pipeline(
    device: &wgpu::Device,
    layout0: &wgpu::BindGroupLayout,
    layout1: &wgpu::BindGroupLayout,
    program: &shaders::RenderProgram,
    format: wgpu::TextureFormat,
    cache: &PipelineCache,
) -> wgpu::RenderPipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("cherenkov external"),
        bind_group_layouts: &[Some(layout0), Some(layout1)],
        immediate_size: 0,
    });
    let component = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    };
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("cherenkov external"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &program.vertex,
            entry_point: Some(program.vertex_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &program.fragment,
            entry_point: Some(program.fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState {
                    color: component,
                    alpha: component,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: cache.handle.as_ref(),
    });
    cache.persist();
    pipeline
}

/// A `w` × `h` texture in `format`.
fn create_target(
    device: &wgpu::Device,
    label: &'static str,
    size: (u32, u32),
    usages: wgpu::TextureUsages,
    format: wgpu::TextureFormat,
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: usages,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// Creates a render target that may become slot zero of a Vulkan tile epoch.
/// When `local_read` is active on Vulkan, allocates the underlying `VkImage`
/// with `VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT` so `RENDERING_LOCAL_READ`
/// barriers and input-attachment reads satisfy Vulkan valid usage (#2570).
fn create_tile_target(
    device: &wgpu::Device,
    #[cfg_attr(
        not(all(unix, not(target_vendor = "apple"))),
        expect(
            unused_variables,
            reason = "only Vulkan inspects adapter memory properties"
        )
    )]
    adapter: &wgpu::Adapter,
    #[cfg_attr(
        not(all(unix, not(target_vendor = "apple"))),
        expect(
            unused_variables,
            reason = "only Vulkan needs INPUT_ATTACHMENT usage on slot zero"
        )
    )]
    local_read: bool,
    label: &'static str,
    size: (u32, u32),
    usages: wgpu::TextureUsages,
    format: wgpu::TextureFormat,
) -> (wgpu::Texture, wgpu::TextureView) {
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if local_read
        && let Some(target) = composite::vulkan::mirror::create_local_read_target(
            device, adapter, label, size, usages, format,
        )
    {
        return target;
    }
    create_target(device, label, size, usages, format)
}

/// Byte size of a `w` × `h` uncompressed texture in `format` — what the
/// diagnostic tracks for target allocations.
pub fn texel_bytes(format: wgpu::TextureFormat) -> u64 {
    u64::from(format.block_copy_size(None).unwrap_or(0))
}

/// `c`'s bytes at its format's texel size, including the `deep` deeper
/// pyramid levels of `⌈d / 2^k⌉` texels each.
fn target_bytes(c: &ScratchTarget, deep: u32) -> u64 {
    let texels: u64 = (0..=deep)
        .map(|k| u64::from(c.width).div_ceil(1 << k) * u64::from(c.height).div_ceil(1 << k))
        .sum();
    texels * texel_bytes(c.texture.format())
}

/// The `image_decode` binding: the transfer table straight 8-bit
/// image sources decode through (`image_storage::transfer_table`).
fn image_decode_buffer(device: &wgpu::Device, use_storage: bool) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("image decode"),
        contents: bytemuck::cast_slice(&image_storage::transfer_table()),
        usage: if use_storage {
            wgpu::BufferUsages::STORAGE
        } else {
            wgpu::BufferUsages::UNIFORM
        },
    })
}

/// `{0, 1, 2, 2, 1, 3}`: the coverage partial pass's indexed draw replays
/// the painter path's ordered triangles while the vertex shader runs once
/// per corner.
fn quad_index_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("quad indices"),
        contents: bytemuck::cast_slice(&[0u16, 1, 2, 2, 1, 3]),
        usage: wgpu::BufferUsages::INDEX,
    })
}

/// Creates the transferable GPU core state (`init` may run synchronously on
/// the calling thread or asynchronously on the blocking pool).
///
/// # Errors
/// Returns initialization and pipeline validation errors from the backend.
#[expect(
    clippy::too_many_lines,
    reason = "adapter and device setup plus pipeline creation form one linear sequence"
)]
#[cfg(not(target_arch = "wasm32"))]
pub fn init(config: GpuConfig) -> Result<(GpuCore, GpuInfo), EngineError> {
    let _diag_guard = diag::Guard::scope(config.alloc_diag.as_ref());
    create_device(&config).and_then(|(instance, adapter, device, queue)| {
        let info = adapter.get_info();
        let supported = adapter.features();
        let timestamp_support = if supported.contains(wgpu::Features::TIMESTAMP_QUERY) {
            TimestampSupport::PassBoundaries
        } else {
            TimestampSupport::Unsupported
        };
        #[cfg(test)]
        let shader_delivery = if config.force_no_storage {
            shaders::ShaderDelivery::WgslNoStorage
        } else {
            shaders::delivery(info.backend, &device)?
        };
        #[cfg(not(test))]
        let shader_delivery = shaders::delivery(info.backend, &device)?;
        let use_storage = shader_delivery.uses_storage_buffers();
        let (layout0, group1) = create_layouts(&device, use_storage);
        fire_probe(
            &config,
            CreationPhase::Layouts,
            Some(&adapter),
            Some(&device),
        )?;
        let scratch_format = scratch_wgpu(config.scratch_format);
        // Specialised fragment shaders from one source file, compiled
        // at build time with a statically selected fragment entry point;
        // the union module is not in this eager
        // set (it materializes with the first union member). On Vulkan
        // and Metal these are the embedded passthrough binaries (#57).
        // What this device — the engine's own or a host's shared one —
        // can keep on chip (#2191). A shared device opened outside
        // `interop::open_vulkan_device` reports `None` here, which is
        // the only visible sign that its host bypassed the engine's
        // creation path.
        #[cfg(all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")))]
        if info.backend == wgpu::Backend::Vulkan {
            tracing::info!(
                access = ?composite::vulkan::device_access(&device),
                "vulkan on-chip composition"
            );
        }
        let eager_core = info.backend != wgpu::Backend::Vulkan && core_pipelines_eager();
        let modules = eager_core.then(|| {
            EAGER_CORE_VARIANTS.map(|v| shader_delivery.engine_programs(&device, v, WORKING_FORMAT))
        });
        fire_probe(
            &config,
            CreationPhase::ShaderModules,
            Some(&adapter),
            Some(&device),
        )?;
        let pipeline_layout = create_pipeline_layout(&device, &layout0, &group1.layout);
        let pipeline_cache = (eager_core || config.pipeline_cache.is_some())
            .then(|| open_pipeline_cache(&device, &config))
            .flatten();
        let mut pipelines = std::array::from_fn(|_| {
            std::array::from_fn(|_| std::array::from_fn(|_| None::<wgpu::RenderPipeline>))
        });
        let mut coverage_pipelines =
            FormatCells::<[[Option<wgpu::RenderPipeline>; 4]; 2]>::default();
        // The closed core set, deduplicated by format slot: when the
        // working and scratch formats coincide every cell lands in one
        // slot and the later iteration's `is_none` skips its duplicates
        // (#170). A surface's own `Rgba32Float` slot is never built here.
        // On Vulkan, eager SPIR-V compilation across 4 parallel threads
        // retains ~35-40 MiB of driver compiler arenas and adds ~3 s startup
        // (#5798), and even a single eager wgpu `Simple` pipeline costs ~7 MiB
        // PSS unused by `vulkan_fast` frames; materialize every Vulkan wgpu
        // pipeline on first use instead.
        if let Some(modules) = &modules {
            // Each shader family compiles independently. Keep formats and blend
            // modes within a family serial so they reuse the shared driver cache.
            // The four workers exist only during initialization; drawing never
            // waits for background compilation or substitutes another pipeline.
            let compiled = std::thread::scope(|scope| {
                let workers = std::array::from_fn::<_, 4, _>(|index| {
                    let variant = EAGER_CORE_VARIANTS[index];
                    let module = &modules[index];
                    let (device, layout, cache) =
                        (&device, &pipeline_layout, pipeline_cache.as_ref());
                    scope.spawn(move || {
                        let mut compiled = Vec::new();
                        for format in [WORKING_FORMAT, scratch_format]
                            .into_iter()
                            .enumerate()
                            .filter_map(|(index, format)| {
                                (index == 0 || format != WORKING_FORMAT).then_some(format)
                            })
                        {
                            for replace in [false, true] {
                                let mode = CoveragePass::Painter(replace);
                                let pipeline = compile_pipeline(
                                    device,
                                    layout,
                                    cache,
                                    &module[mode.program()],
                                    format,
                                    mode,
                                )?;
                                compiled.push((format_slot(format), replace, pipeline));
                            }
                        }
                        Ok::<_, EngineError>((variant, compiled))
                    })
                });
                workers
                    .into_iter()
                    .map(|worker| worker.join().expect("pipeline compiler panicked"))
                    .collect::<Result<Vec<_>, EngineError>>()
            })?;
            for (variant, compiled) in compiled {
                for (slot, replace, pipeline) in compiled {
                    pipelines[slot][usize::from(replace)][variant] = Some(pipeline);
                }
            }
            for (cell, phase) in coverage_pipelines[format_slot(WORKING_FORMAT)][0]
                .iter_mut()
                .zip([CoveragePhase::Opaque, CoveragePhase::Partial])
            {
                let mode = CoveragePass::Coverage(phase);
                *cell = Some(compile_pipeline(
                    &device,
                    &pipeline_layout,
                    pipeline_cache.as_ref(),
                    &modules[0][mode.program()],
                    WORKING_FORMAT,
                    mode,
                )?);
            }
            persist_pipeline_cache(pipeline_cache.as_ref(), &config);
        }
        // The pipelines own their compiled programs. Drop only the temporary
        // compilation cache here; configured disk caches keep their existing
        // renderer lifetime and persistence behavior.
        let pipeline_cache = config.pipeline_cache.as_ref().and(pipeline_cache);
        fire_probe(
            &config,
            CreationPhase::CorePipelines,
            Some(&adapter),
            Some(&device),
        )?;
        let initial_instances = size_of::<instance::Instance>() as u64 * 16;
        let use_direct = use_storage
            && info.device_type == wgpu::DeviceType::IntegratedGpu
            && device
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
        let (direct_uploads, globals, instances, stops) = if use_direct {
            let direct = upload::DirectUploads::new(&device, initial_instances, 32 * 16, 256);
            let (inst_buf, stop_buf, glob_buf) = direct.initial_buffers();
            (
                Some(direct),
                glob_buf,
                FrameTable::Storage(inst_buf),
                FrameTable::Storage(stop_buf),
            )
        } else {
            let globals = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("globals"),
                // One 256-byte stride slot: a single pass's Globals entry.
                size: 256,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let instances = FrameTable::new(&device, "instances", initial_instances, use_storage);
            let stops = FrameTable::new(&device, "stops", 32 * 16, use_storage);
            (None, globals, instances, stops)
        };
        let quad_indices = quad_index_buffer(&device);
        let image_decode = image_decode_buffer(&device, use_storage);
        diag::create(&device, "globals", globals.size());
        diag::create(&device, "instances", instances.size());
        diag::create(&device, "stops", stops.size());
        diag::create(&device, "image decode", image_decode.size());
        fire_probe(
            &config,
            CreationPhase::Buffers,
            Some(&adapter),
            Some(&device),
        )?;
        let atlas = Atlas::new(&device, config.budget.gpu.0);
        fire_probe(&config, CreationPhase::Atlas, Some(&adapter), Some(&device))?;
        let arena_placeholder = use_storage.then(|| arena_placeholder(&device));
        let bind0 = make_bind0(
            &device,
            &layout0,
            &EngineBuffers {
                globals: &globals,
                instances: &instances,
                stops: &stops,
                arena: arena_placeholder.as_ref(),
                image_decode: &image_decode,
            },
            &atlas,
        );
        let dummy_usages = {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            {
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT
            }
            #[cfg(not(all(unix, not(target_vendor = "apple"))))]
            {
                wgpu::TextureUsages::TEXTURE_BINDING
            }
        };
        #[cfg_attr(
            not(all(unix, not(target_vendor = "apple"))),
            expect(
                unused_variables,
                reason = "only the Vulkan executor transitions the dummy texture (#2191)"
            )
        )]
        let (dummy, dummy_view) = create_target(
            &device,
            "dummy source",
            (1, 1),
            dummy_usages,
            WORKING_FORMAT,
        );
        diag::create(&device, "dummy source", 8);
        let (_, dummy_uint_view) = create_target(
            &device,
            "dummy uint source",
            (1, 1),
            wgpu::TextureUsages::TEXTURE_BINDING,
            wgpu::TextureFormat::R8Uint,
        );
        diag::create(&device, "dummy uint source", 1);
        fire_probe(
            &config,
            CreationPhase::BindGroups,
            Some(&adapter),
            Some(&device),
        )?;
        let timestamps =
            config.timestamps && device.features().contains(wgpu::Features::TIMESTAMP_QUERY);
        let pass_start_on_encoder = timestamps
            && device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
        // On Vulkan with `vulkan_fast` (`Spirv`), steady fast-pass frames use
        // `VulkanFastPass`'s own `vk::QueryPool`, so defer wgpu's query set and
        // resolve buffer until a non-fast pass actually needs them.
        let defer_wgpu_queries = {
            #[cfg(all(unix, not(target_vendor = "apple"), cherenkov_spirv))]
            {
                shader_delivery == shaders::ShaderDelivery::Spirv
            }
            #[cfg(not(all(unix, not(target_vendor = "apple"), cherenkov_spirv)))]
            {
                false
            }
        };
        let (query_set, query_buffer) = if timestamps && !defer_wgpu_queries {
            (
                Some(device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("frame timestamps"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2 * TIMESTAMP_FRAMES_PER_SET,
                })),
                Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("timestamp resolve"),
                    size: 16,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                })),
            )
        } else {
            (None, None)
        };
        if let Some(buffer) = &query_buffer {
            diag::create(&device, "frame timestamps", 0);
            diag::create(&device, "timestamp resolve", buffer.size());
        }
        fire_probe(
            &config,
            CreationPhase::Timestamps,
            Some(&adapter),
            Some(&device),
        )?;
        // Two queries per frame, reserving 64 independent frame ranges.
        let query_capacity = if query_set.is_some() { 2 } else { 0 };
        let query_pool = query_set.as_ref().map_or_else(Vec::new, |set| {
            (1..TIMESTAMP_FRAMES_PER_SET)
                .map(|slot| (set.clone(), slot * 2, 2))
                .collect()
        });
        // The silhouette-blur pipeline is built at the first frame with a
        // shadow, not here (#170 — shadow-free engines pay for none).
        fire_probe(
            &config,
            CreationPhase::ShadowBlur,
            Some(&adapter),
            Some(&device),
        )?;
        // The Vulkan external-frame context is built at the first native
        // frame's registration, not here (#170 — idle engines pay for no
        // native descriptors or pipelines).
        fire_probe(
            &config,
            CreationPhase::ExternalNative,
            Some(&adapter),
            Some(&device),
        )?;
        fire_probe(
            &config,
            CreationPhase::Complete,
            Some(&adapter),
            Some(&device),
        )?;
        // Probe tile-composition eligibility once at init, and defer creating
        // the `Mirror` (and its shader modules) until the first planned tile
        // epoch so single-pass scenes pay zero tile-mirror overhead (#2191,
        // #5798).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let tile_mirror = {
            #[cfg(test)]
            let eligible = composite::vulkan::device_eligibility_with_override(
                &device,
                &adapter,
                config.vulkan_tile_override,
            );
            #[cfg(not(test))]
            let eligible = composite::vulkan::device_eligibility(&device, &adapter);
            match eligible {
                Ok(eligible) => TileMirror::Pending(eligible),
                Err(declined) => {
                    tracing::info!(?declined, "vulkan tile composition unavailable");
                    TileMirror::Declined(declined)
                }
            }
        };
        let gpu_cov = gpu_cov::GpuCoverage::new(
            &device,
            crate::interop::suballocation_limit(info.backend),
            config.budget.gpu.0 / gpu_cov::BUDGET_SHARE,
            PipelineCache::new(pipeline_cache.as_ref(), &config),
        );
        let pipeline_cache = PipelineCache::new(pipeline_cache.as_ref(), &config);
        #[cfg(target_vendor = "apple")]
        let metal_fast = (shader_delivery == shaders::ShaderDelivery::Metallib)
            .then(|| metal_fast::MetalFastPass::new(&device, timestamps))
            .flatten();
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let vulkan_fast = (shader_delivery == shaders::ShaderDelivery::Spirv)
            .then(|| vulkan_fast::VulkanFastPass::new(&device, timestamps))
            .flatten();
        let bound_instance_size = instances.size();
        let bound_stop_size = stops.size();
        let renderer = GpuCore {
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            preparation: PreparationPool::new(cherenkov::workers::count(None)?),
            instance,
            adapter,
            presenter: None,
            #[cfg_attr(
                not(any(target_vendor = "apple", target_os = "android", target_arch = "wasm32")),
                expect(
                    clippy::zero_sized_map_values,
                    reason = "no plane realization exists on this platform, so the map stays empty"
                )
            )]
            planes: FxHashMap::default(),
            plane_only: Vec::new(),
            plan_scratch: planes::PlanScratch::default(),
            next_plan: planes::Plan::default(),
            candidates: FxHashMap::default(),
            candidate_frames: FxHashMap::default(),
            ready_sets: Vec::new(),
            ready: FxHashSet::default(),
            shader_delivery,
            shaders: paint::Registry::default(),
            #[cfg(not(target_arch = "wasm32"))]
            pending_shaders: FxHashMap::default(),
            backdrop_shaders: FxHashMap::default(),
            content_shaders: FxHashMap::default(),
            shadow_blur: None,
            resolve: None,
            reduce: None,
            space_convert: None,
            last_frame: None,
            origin: None,
            max_texture: device.limits().max_texture_dimension_2d,
            device,
            queue,
            pipelines,
            coverage_pipelines,
            painter_analytic_pipelines: Default::default(),
            painter_rect_pipelines: Default::default(),
            glyph_fast_layout0: None,
            glyph_fast_pipeline_layout: None,
            glyph_fast_pipelines: Default::default(),
            glyph_fast_bind0: None,
            pipeline_layout,
            #[cfg(target_vendor = "apple")]
            tile_executor: composite::metal::Executor::default(),
            #[cfg(all(unix, not(target_vendor = "apple")))]
            tile_mirror,
            #[cfg(target_vendor = "apple")]
            metal_fast,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            vulkan_fast,
            #[cfg(unix)]
            fast_ts: None,
            pipeline_cache,
            scratch_format,
            layout0,
            group1,
            globals,
            instances,
            stops,
            image_decode,
            quad_indices,
            bind0,
            dummy_view,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            dummy,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            dummy_state: FastPassState::NeedsInit,
            dummy_uint_view,
            ext_layout: None,
            external_pipes: Default::default(),
            #[cfg(target_vendor = "apple")]
            apple_release_event: None,
            #[cfg(target_vendor = "apple")]
            apple_release_value: 0,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            native: None,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            native_error: None,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            submit_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            #[cfg_attr(
                not(target_os = "linux"),
                expect(
                    clippy::zero_sized_map_values,
                    reason = "no export pool exists on this platform, so the map stays empty"
                )
            )]
            exports: FxHashMap::default(),
            bound_atlas: 0,
            bound_instance_size,
            arena_placeholder,
            bound_arena_gen: 0,
            gpu_cov,
            bound_stop_size,
            bound_globals_size: 256,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            frame_tables_gen: 1,
            atlas,
            commit_writes: glyph::CellWrites::default(),
            pending_origins: Vec::new(),
            gpu_draw_ranges: Vec::new(),
            commit_touches: Vec::new(),
            surfaces: FxHashMap::default(),
            producers: FxHashMap::default(),
            pending_retire: FxHashSet::default(),
            fonts: FxHashMap::default(),
            fonts_gen: 0,
            text_layouts: cherenkov::TextLayouts::default(),
            images: FxHashMap::default(),
            bitmaps: FxHashMap::default(),
            images_gen: 0,
            image_replacements: 0,
            timestamps,
            pass_start_on_encoder,
            query_set,
            query_base: 0,
            query_pool,
            pending_queries: VecDeque::new(),
            frame_submission: None,
            uploads: upload::Uploads::default(),
            #[cfg(not(target_arch = "wasm32"))]
            direct_uploads,
            #[cfg(not(target_arch = "wasm32"))]
            direct_bindings_synced: true,
            query_buffer,
            query_staging: Vec::new(),
            ready_flags: Vec::new(),
            inputs_scratch: Vec::new(),
            pending_scratch: Vec::new(),
            results_scratch: Vec::new(),
            query_capacity,
            pending_timestamps: VecDeque::new(),
            timings: Vec::new(),
            frame_pass_count: 0,
            pass_meta: Vec::new(),
            wait_timeout: config.wait_timeout,
            scratch_idle: config.scratch_idle,
            tracker: Arc::new(SubmissionTracker::default()),
            diag: config.alloc_diag.clone(),
            config,
            projective: None,
            frame_count: 0,
        };
        Ok((
            renderer,
            GpuInfo {
                name: info.name,
                backend: format!("{:?}", info.backend),
                vendor: info.vendor,
                device: info.device,
                device_type: format!("{:?}", info.device_type),
                driver: info.driver,
                driver_info: info.driver_info,
                timestamps: timestamp_support,
            },
        ))
    })
}

#[cfg(target_arch = "wasm32")]
#[allow(
    clippy::future_not_send,
    reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
)]
#[expect(
    clippy::too_many_lines,
    reason = "adapter and device requests plus pipeline setup form one linear sequence"
)]
pub async fn init(config: GpuConfig) -> Result<(GpuCore, GpuInfo), EngineError> {
    let _diag_guard = diag::Guard::scope(config.alloc_diag.as_ref());
    let (instance, adapter, device, queue) = create_device(&config).await?;
    let info = adapter.get_info();
    let supported = adapter.features();
    let timestamp_support = if supported.contains(wgpu::Features::TIMESTAMP_QUERY) {
        TimestampSupport::PassBoundaries
    } else {
        TimestampSupport::Unsupported
    };
    let shader_delivery = shaders::delivery(info.backend, &device)?;
    let use_storage = shader_delivery.uses_storage_buffers();
    let (layout0, group1) = create_layouts(&device, use_storage);
    fire_probe(
        &config,
        CreationPhase::Layouts,
        Some(&adapter),
        Some(&device),
    )?;
    let scratch_format = scratch_wgpu(config.scratch_format);
    // Specialised fragment shaders with statically selected entry points;
    // the union module is not in this eager set. WebGPU/WebGL2 keep WGSL (#57).
    let shader_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let modules =
        EAGER_CORE_VARIANTS.map(|v| shader_delivery.engine_programs(&device, v, WORKING_FORMAT));
    if let Some(error) = shader_scope.pop().await {
        return Err(EngineError::Backend(error.to_string()));
    }
    fire_probe(
        &config,
        CreationPhase::ShaderModules,
        Some(&adapter),
        Some(&device),
    )?;
    let pipeline_layout = create_pipeline_layout(&device, &layout0, &group1.layout);
    let pipeline_cache = open_pipeline_cache(&device, &config);
    let mut pipelines = std::array::from_fn(|_| {
        std::array::from_fn(|_| std::array::from_fn(|_| None::<wgpu::RenderPipeline>))
    });
    // The closed core set, deduplicated by format slot: when the working
    // and scratch formats coincide every cell lands in one slot and the
    // later iteration's `is_none` skips its duplicates (#170). wasm
    // always prepares these eagerly — async creation cannot run inside
    // the synchronous encode loop — and a surface's own `Rgba32Float`
    // cells in `prepare_lazy_pipelines` before its first frame.
    for format in [WORKING_FORMAT, scratch_format] {
        let slot = format_slot(format);
        for replace in [false, true] {
            for (variant, module) in EAGER_CORE_VARIANTS.iter().zip(&modules) {
                let cell = &mut pipelines[slot][usize::from(replace)][*variant];
                if cell.is_none() {
                    let mode = CoveragePass::Painter(replace);
                    *cell = Some(
                        create_pipeline(
                            &device,
                            &config,
                            &pipeline_layout,
                            pipeline_cache.as_ref(),
                            &module[mode.program()],
                            format,
                            mode,
                        )
                        .await?,
                    );
                }
            }
        }
    }
    let opaque = CoveragePass::Coverage(CoveragePhase::Opaque);
    let partial = CoveragePass::Coverage(CoveragePhase::Partial);
    let simple_coverage = <[_; 2]>::from(
        futures_util::future::try_join(
            create_pipeline(
                &device,
                &config,
                &pipeline_layout,
                pipeline_cache.as_ref(),
                &modules[0][opaque.program()],
                WORKING_FORMAT,
                opaque,
            ),
            create_pipeline(
                &device,
                &config,
                &pipeline_layout,
                pipeline_cache.as_ref(),
                &modules[0][partial.program()],
                WORKING_FORMAT,
                partial,
            ),
        )
        .await?,
    )
    .map(Some);
    let mut coverage_pipelines = FormatCells::<[[Option<wgpu::RenderPipeline>; 4]; 2]>::default();
    let [opaque_pipe, partial_pipe] = simple_coverage;
    coverage_pipelines[format_slot(WORKING_FORMAT)][0] = [opaque_pipe, partial_pipe, None, None];
    fire_probe(
        &config,
        CreationPhase::CorePipelines,
        Some(&adapter),
        Some(&device),
    )?;
    let globals = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("globals"),
        // One 256-byte stride slot: a single pass's Globals entry.
        size: 256,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let instances = FrameTable::new(
        &device,
        "instances",
        size_of::<instance::Instance>() as u64 * 16,
        use_storage,
    );
    let stops = FrameTable::new(&device, "stops", 32 * 16, use_storage);
    let quad_indices = quad_index_buffer(&device);
    let image_decode = image_decode_buffer(&device, use_storage);
    diag::create(&device, "globals", globals.size());
    diag::create(&device, "instances", instances.size());
    diag::create(&device, "stops", stops.size());
    diag::create(&device, "image decode", image_decode.size());
    fire_probe(
        &config,
        CreationPhase::Buffers,
        Some(&adapter),
        Some(&device),
    )?;
    let atlas = Atlas::new(&device, config.budget.gpu.0);
    fire_probe(&config, CreationPhase::Atlas, Some(&adapter), Some(&device))?;
    let arena_placeholder = use_storage.then(|| arena_placeholder(&device));
    let bind0 = make_bind0(
        &device,
        &layout0,
        &EngineBuffers {
            globals: &globals,
            instances: &instances,
            stops: &stops,
            arena: arena_placeholder.as_ref(),
            image_decode: &image_decode,
        },
        &atlas,
    );
    let (_, dummy_view) = create_target(
        &device,
        "dummy source",
        (1, 1),
        wgpu::TextureUsages::TEXTURE_BINDING,
        WORKING_FORMAT,
    );
    diag::create(&device, "dummy source", 8);
    let (_, dummy_uint_view) = create_target(
        &device,
        "dummy uint source",
        (1, 1),
        wgpu::TextureUsages::TEXTURE_BINDING,
        wgpu::TextureFormat::R8Uint,
    );
    diag::create(&device, "dummy uint source", 1);
    fire_probe(
        &config,
        CreationPhase::BindGroups,
        Some(&adapter),
        Some(&device),
    )?;
    let timestamps =
        config.timestamps && device.features().contains(wgpu::Features::TIMESTAMP_QUERY);
    let pass_start_on_encoder = timestamps
        && device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
    let (query_set, query_buffer) = if timestamps {
        (
            Some(device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2 * TIMESTAMP_FRAMES_PER_SET,
            })),
            Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("timestamp resolve"),
                size: 16,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })),
        )
    } else {
        (None, None)
    };
    if let Some(buffer) = &query_buffer {
        diag::create(&device, "frame timestamps", 0);
        diag::create(&device, "timestamp resolve", buffer.size());
    }
    fire_probe(
        &config,
        CreationPhase::Timestamps,
        Some(&adapter),
        Some(&device),
    )?;
    // Two queries per frame, reserving 64 independent frame ranges.
    let query_capacity = if query_set.is_some() { 2 } else { 0 };
    let query_pool = query_set.as_ref().map_or_else(Vec::new, |set| {
        (1..TIMESTAMP_FRAMES_PER_SET)
            .map(|slot| (set.clone(), slot * 2, 2))
            .collect()
    });
    // The silhouette-blur pipeline is built at the first frame with a
    // shadow, not here (#170 — shadow-free engines pay for none).
    fire_probe(
        &config,
        CreationPhase::ShadowBlur,
        Some(&adapter),
        Some(&device),
    )?;
    fire_probe(
        &config,
        CreationPhase::Complete,
        Some(&adapter),
        Some(&device),
    )?;
    let gpu_cov = gpu_cov::GpuCoverage::new(
        &device,
        crate::interop::suballocation_limit(info.backend),
        config.budget.gpu.0 / gpu_cov::BUDGET_SHARE,
        PipelineCache::new(pipeline_cache.as_ref(), &config),
    );
    let pipeline_cache = PipelineCache::new(pipeline_cache.as_ref(), &config);
    let bound_instance_size = instances.size();
    let bound_stop_size = stops.size();
    let renderer = GpuCore {
        instance,
        adapter,
        presenter: None,
        #[cfg_attr(
            not(any(target_vendor = "apple", target_os = "android", target_arch = "wasm32")),
            expect(
                clippy::zero_sized_map_values,
                reason = "no plane realization exists on this platform, so the map stays empty"
            )
        )]
        planes: FxHashMap::default(),
        plane_only: Vec::new(),
        plan_scratch: planes::PlanScratch::default(),
        next_plan: planes::Plan::default(),
        candidates: FxHashMap::default(),
        candidate_frames: FxHashMap::default(),
        ready_sets: Vec::new(),
        ready: FxHashSet::default(),
        shader_delivery,
        shaders: paint::Registry::default(),
        backdrop_shaders: FxHashMap::default(),
        content_shaders: FxHashMap::default(),
        lazy_modules: FxHashMap::default(),
        shadow_blur: None,
        resolve: None,
        reduce: None,
        space_convert: None,
        last_frame: None,
        origin: None,
        max_texture: device.limits().max_texture_dimension_2d,
        device,
        queue,
        pipelines,
        coverage_pipelines,
        painter_analytic_pipelines: Default::default(),
        painter_rect_pipelines: Default::default(),
        glyph_fast_layout0: None,
        glyph_fast_pipeline_layout: None,
        glyph_fast_pipelines: Default::default(),
        glyph_fast_bind0: None,
        pipeline_layout,
        pipeline_cache,
        scratch_format,
        layout0,
        group1,
        globals,
        instances,
        stops,
        image_decode,
        quad_indices,
        arena_placeholder,
        bound_arena_gen: 0,
        gpu_cov,
        bind0,
        dummy_view,
        dummy_uint_view,
        ext_layout: None,
        external_pipes: Default::default(),
        #[cfg_attr(
            not(target_os = "linux"),
            expect(
                clippy::zero_sized_map_values,
                reason = "no export pool exists on this platform, so the map stays empty"
            )
        )]
        exports: FxHashMap::default(),
        bound_atlas: 0,
        bound_instance_size,
        bound_stop_size,
        bound_globals_size: 256,
        #[cfg(all(unix, not(target_vendor = "apple")))]
        frame_tables_gen: 1,
        atlas,
        commit_writes: glyph::CellWrites::default(),
        pending_origins: Vec::new(),
        gpu_draw_ranges: Vec::new(),
        commit_touches: Vec::new(),
        surfaces: FxHashMap::default(),
        producers: FxHashMap::default(),
        pending_retire: FxHashSet::default(),
        fonts: FxHashMap::default(),
        fonts_gen: 0,
        text_layouts: cherenkov::TextLayouts::default(),
        images: FxHashMap::default(),
        bitmaps: FxHashMap::default(),
        images_gen: 0,
        image_replacements: 0,
        timestamps,
        pass_start_on_encoder,
        query_set,
        query_base: 0,
        query_pool,
        pending_queries: VecDeque::new(),
        frame_submission: None,
        uploads: upload::Uploads::default(),
        query_buffer,
        query_staging: Vec::new(),
        ready_flags: Vec::new(),
        inputs_scratch: Vec::new(),
        pending_scratch: Vec::new(),
        results_scratch: Vec::new(),
        query_capacity,
        pending_timestamps: VecDeque::new(),
        timings: Vec::new(),
        frame_pass_count: 0,
        pass_meta: Vec::new(),
        wait_timeout: config.wait_timeout,
        scratch_idle: config.scratch_idle,
        tracker: Arc::new(SubmissionTracker::default()),
        diag: config.alloc_diag.clone(),
        config,
        projective: None,
        frame_count: 0,
    };
    Ok((
        renderer,
        GpuInfo {
            name: info.name,
            backend: format!("{:?}", info.backend),
            vendor: info.vendor,
            device: info.device,
            device_type: format!("{:?}", info.device_type),
            driver: info.driver,
            driver_info: info.driver_info,
            timestamps: timestamp_support,
        },
    ))
}

/// The stack entries the surface's committed plan promotes, each with its
/// installed frame and install generation — optionally only `updates`'s
/// layers.
fn plane_stack<'a, 'p: 'a>(
    surface: &'a SurfaceState,
    tree: &'a cherenkov::SurfaceTree,
    producers: &'a FxHashMap<ProducerId, &'p external::Slot>,
    updates: Option<&'a FxHashSet<LayerId>>,
) -> impl Iterator<Item = planes::Plane<'a>> + 'a {
    surface
        .plan
        .planes
        .iter()
        .filter(move |placement| updates.is_none_or(|updates| updates.contains(&placement.layer)))
        .map(|placement| {
            if let Some(hosted) = surface.hosted.get(&placement.layer) {
                return planes::Plane {
                    placement,
                    content: planes::PlaneContent::Hosted {
                        object: &hosted.object,
                        extent: hosted.extent,
                    },
                };
            }
            if placement.source == planes::Source::HostWindow {
                return planes::Plane {
                    placement,
                    content: planes::PlaneContent::HostWindow {
                        window: tree
                            .layer(placement.layer)
                            .host_window()
                            .expect("a host-window plane is a marked layer"),
                    },
                };
            }
            let content = surface
                .bindings
                .get(&placement.layer)
                .and_then(|binding| producers.get(&binding.producer()).copied())
                .map_or_else(
                    || {
                        let capture = surface.static_layers[&placement.layer]
                            .capture
                            .as_ref()
                            .expect("promoted pixels are captured");
                        planes::PlaneContent::Raster {
                            view: capture.source.as_ref().map(|(_, view)| view),
                            generation: capture.generation,
                            range: surface.static_layers[&placement.layer].range,
                        }
                    },
                    |slot| planes::PlaneContent::Frame {
                        frame: &slot.frame,
                        generation: slot.generation,
                    },
                );
            planes::Plane { placement, content }
        })
}

/// `surf`'s promotion candidates — its hosted layers, the producer
/// bindings whose current frame a plane can show, each at its binding's
/// output size, and its quiet recorded layers — filled into `candidates`,
/// which keeps its allocation between fills (#90).
fn plane_candidates<'a>(
    surf: &SurfaceState,
    tree: &cherenkov::SurfaceTree,
    producers: &FxHashMap<ProducerId, &external::Slot>,
    candidates: &'a mut FxHashMap<LayerId, planes::Candidate>,
) -> &'a FxHashMap<LayerId, planes::Candidate> {
    candidates.clear();
    candidates.extend(
        surf.hosted
            .iter()
            .map(|(&layer, hosted)| (layer, hosted.candidate())),
    );
    candidates.extend(tree.layers().filter_map(|(layer, node)| {
        node.host_window().map(|_| {
            (
                layer,
                planes::Candidate {
                    size: (0, 0),
                    raster: kurbo::Affine::IDENTITY,
                    source: planes::Source::HostWindow,
                },
            )
        })
    }));
    candidates.extend(surf.bindings.iter().filter_map(|(layer, binding)| {
        let slot = producers.get(&binding.producer()).copied()?;
        slot.on_plane.then_some((
            *layer,
            planes::Candidate {
                size: slot.size,
                raster: kurbo::Affine::scale_non_uniform(
                    f64::from(binding.size.0) / f64::from(slot.size.0),
                    f64::from(binding.size.1) / f64::from(slot.size.1),
                ),
                source: planes::Source::Frame,
            },
        ))
    }));
    candidates.extend(surf.static_layers.iter().filter_map(|(&layer, entry)| {
        let domain = entry.domain?;
        (entry.range == present::ColorRange::HighDynamicRange
            || entry.quiet_frames >= entry.quiet_required)
            .then_some((
                layer,
                planes::Candidate {
                    size: domain.size,
                    raster: domain.raster(),
                    source: planes::Source::Recorded,
                },
            ))
    }));
    candidates
}

fn plane_frames<'a>(
    surf: &SurfaceState,
    producers: &FxHashMap<ProducerId, &external::Slot>,
    frames: &'a mut FxHashMap<LayerId, (ExternalFrame, u64)>,
) -> &'a FxHashMap<LayerId, (ExternalFrame, u64)> {
    frames.clear();
    frames.extend(surf.bindings.iter().filter_map(|(layer, binding)| {
        let slot = producers.get(&binding.producer()).copied()?;
        slot.on_plane
            .then_some((*layer, (slot.frame.clone(), slot.generation)))
    }));
    frames
}

impl GpuCore {
    /// [`Renderer::add_image`]'s work, awaiting the device's report.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::future_not_send,
            reason = "the browser engine is single-threaded and runs on the page's event loop"
        )
    )]
    async fn register_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> Result<(), ResourceError> {
        let size = (image.width, image.height);
        let data = image_storage::Upload::new(&image, self.device.features())?;
        let image = upload_image(&self.device, &self.queue, size, &data).await?;
        self.images.insert(id.raw(), image);
        self.images_gen += 1;
        Ok(())
    }

    /// [`Renderer::replace_image`]'s work, awaiting the device's report.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::future_not_send,
            reason = "the browser engine is single-threaded and runs on the page's event loop"
        )
    )]
    async fn swap_image(&mut self, id: ImageId, image: ImageUpload) -> Result<(), ResourceError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        let data = image_storage::Upload::new(&image, self.device.features())?;
        let size = (image.width, image.height);
        let current = self
            .images
            .get(&id.raw())
            .expect("replace targets a registered image");
        if (current.width, current.height) == size
            && current.texture.format() == data.format
            && current.sampling_flags == data.flags
        {
            // The copy is queued ahead of the next submission, after every
            // frame already submitted, so no frame samples a partly
            // written texture. The view is unchanged: bind groups and
            // lowered paints stay valid.
            write_image(&self.device, &self.queue, &current.texture, size, &data).await?;
            // Local images that sampled the previous pixels are no longer
            // current.
            self.image_replacements += 1;
            self.images
                .get_mut(&id.raw())
                .expect("registered image")
                .revision += 1;
            return Ok(());
        }
        let revision = current.revision + 1;
        let mut replacement = upload_image(&self.device, &self.queue, size, &data).await?;
        replacement.revision = revision;
        self.image_replacements += 1;
        let old = self
            .images
            .insert(id.raw(), replacement)
            .expect("replace targets a registered image");
        self.images_gen += 1;
        diag::retire(
            &self.device,
            diag::RetireArgs {
                label: "image",
                class: diag::Class::Image,
                bytes: old.bytes(),
                used_in_latest_submit: true,
                reason: "replace_image",
            },
        );
        // #169 A4: bind groups created against the replaced view are
        // stale — `Registered(id)` now binds the new texture; submitted
        // encoders keep the old one until completion. Lowering resolved
        // the old dimensions into the image's paints, so content sampling
        // it is lowered again.
        let images_gen = self.images_gen;
        let mask_gen = self.atlas.mask_texture_generation();
        for surf in self.surfaces.values_mut() {
            retire_binds1(
                surf,
                &self.device,
                images_gen,
                mask_gen,
                "image replaced",
                |key| key.2 == Some(lower::ImageSource::Registered(id.raw())),
            );
            for content in surf.layers.values_mut() {
                content.invalidate_image(id);
            }
        }
        Ok(())
    }
}

impl Renderer for GpuRenderer {
    type Target = GpuTarget;
    type Font = PreparedFont;
    type Teardown = GpuCore;
    #[cfg(not(target_arch = "wasm32"))]
    type PendingReadback = PendingGpuReadback;

    fn into_teardown(self) -> Self::Teardown {
        self.core
    }

    fn create_surface(
        &mut self,
        id: SurfaceId,
        mut target: GpuTarget,
        waker: cherenkov::CompletionWaker,
    ) -> Result<SurfaceInfo, SurfaceError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        diag::set_surface(Some(id.raw()));
        let size = self.target_size(&target)?;
        let format = surface_format(&self.device, &target)?;
        let ranges = target.take_content_ranges();
        let (window, textures, refresh, presents) = match target {
            GpuTarget::Offscreen(offscreen) => (None, None, offscreen.refresh, false),
            GpuTarget::Texture(texture) => (None, Some(texture.textures), texture.refresh, false),
            #[cfg(target_os = "android")]
            GpuTarget::SurfaceControl(target) => {
                let refresh = self.surface_control(id, &target, waker.clone())?;
                (None, None, refresh, true)
            }
            #[cfg(target_os = "linux")]
            GpuTarget::Dmabuf(target) => (None, None, self.dmabuf_export(id, &target)?, true),
            #[cfg(target_arch = "wasm32")]
            GpuTarget::Dom(target) => (None, None, self.dom_planes(id, &target)?, true),
            GpuTarget::Window(window) => {
                let refresh = window.refresh;
                // Only Apple windows complete work after a render: a
                // promoted plane's attach on the main queue.
                #[cfg(target_vendor = "apple")]
                let surface = self.open_window(id, window, size, waker.clone())?;
                #[cfg(not(target_vendor = "apple"))]
                let surface = self.open_window(id, window, size)?;
                (surface, None, refresh, true)
            }
        };
        let promotes = self.planes.contains_key(&id);
        let local_read = self.local_read_targets();
        let (target, view) = create_tile_target(
            &self.device,
            &self.adapter,
            local_read,
            "surface target",
            size,
            TARGET_USAGES,
            format,
        );
        notify_texture(textures.as_ref(), &target);
        diag::create(
            &self.device,
            "surface target",
            u64::from(size.0) * u64::from(size.1) * texel_bytes(format),
        );
        self.surfaces.insert(
            id,
            Box::new(SurfaceState::new(
                window,
                textures,
                ranges,
                refresh,
                (target, view),
                waker,
                promotes,
            )),
        );
        diag::set_surface(None);
        // The system composites a surface with planes: the engine never
        // holds its whole image.
        Ok(SurfaceInfo {
            max_dimension: self.max_texture,
            size,
            readable: !promotes,
            presents,
        })
    }

    fn set_visibility(&mut self, id: SurfaceId, visibility: Visibility) {
        let surface = self
            .surfaces
            .get_mut(&id)
            .expect("visibility of a created surface");
        // The producers' and filters' wakes already follow the announced
        // visibility through the surface's waker; this decides what a frame
        // lists and what counts in `FrameRedraw`.
        surface.visibility = visibility;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "rebuilds surface targets, parts, planes and swapchain on resize"
    )]
    fn resize_surface(&mut self, id: SurfaceId, size: (u32, u32)) {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        diag::set_surface(Some(id.raw()));
        let local_read = core.local_read_targets();
        let Some(state) = core.surfaces.get_mut(&id) else {
            diag::set_surface(None);
            return;
        };
        let (target, view) = create_tile_target(
            &core.device,
            &core.adapter,
            local_read,
            "surface target",
            size,
            TARGET_USAGES,
            state.format,
        );
        if let Some(window) = &mut state.window {
            window.resize(&core.device, size);
        }
        notify_texture(state.textures.as_ref(), &target);
        let dropped = state.binds1.len() as u64;
        if dropped > 0 {
            diag::bind_groups_dropped(&core.device, dropped, "resize");
        }
        let scratch_bytes: u64 = state
            .scratch
            .values()
            .map(|s| u64::from(s.width) * u64::from(s.height) * texel_bytes(s.texture.format()))
            .sum();
        let backdrop_bytes: u64 = state
            .backdrop
            .iter()
            .flatten()
            .map(|s| u64::from(s.width) * u64::from(s.height) * texel_bytes(s.texture.format()))
            .sum();
        let old_target =
            u64::from(state.size.0) * u64::from(state.size.1) * texel_bytes(state.target.format());
        for (label, bytes) in [
            ("isolation scratch", scratch_bytes),
            ("blend backdrop", backdrop_bytes),
            ("backdrop staging", state.staging_bytes()),
            (
                "coverage depth",
                state
                    .coverage_depth
                    .as_ref()
                    .map_or(0, CoverageDepth::resident_bytes),
            ),
        ] {
            if bytes > 0 {
                diag::retire(
                    &core.device,
                    diag::RetireArgs {
                        label,
                        class: diag::Class::Target,
                        bytes,
                        used_in_latest_submit: true,
                        reason: "resize",
                    },
                );
            }
        }
        state.replace_target(size, target, view);
        #[cfg(target_vendor = "apple")]
        if let Some(fast) = &mut core.metal_fast {
            fast.invalidate_target(id);
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(fast) = &mut core.vulkan_fast {
            fast.invalidate_target(id);
        }
        for part in &mut state.parts {
            *part = create_tile_target(
                &core.device,
                &core.adapter,
                local_read,
                "engine part",
                size,
                TARGET_USAGES,
                state.format,
            );
        }
        if let Some(system) = core.planes.get_mut(&id) {
            planes::SystemPlanes::resize(system, size);
        }
        #[cfg(target_os = "linux")]
        if let Some(export) = core.exports.get_mut(&id) {
            export.resize(size);
        }
        state.coverage_depth = None;
        state.scratch.clear();
        #[cfg(target_vendor = "apple")]
        state.tile_targets.clear();
        state.backdrop = Default::default();
        state.backdrop_cleared = Default::default();
        state.staging = Default::default();
        state.staging_bind = Default::default();
        state.retire_binds(&core.device);
        state.painter_replays.clear();
        state.bind_gen += 1;
        diag::grow(
            &core.device,
            "surface target",
            diag::Class::Target,
            old_target,
            u64::from(size.0) * u64::from(size.1) * texel_bytes(state.format),
            0,
            true,
        );
        diag::set_surface(None);
    }

    /// The band of host window `window_id` on surface `id` — the content
    /// above the mark naming that window (water-rs/waterui#2225). The
    /// target is an ordinary window: its
    /// swapchain is the band's presentation surface, which the surface's
    /// plane system fills with that region's engine composition.
    ///
    /// # Contract
    /// A target that is not a window, or a surface that presents through no
    /// `SurfaceControl` plane system, is a contract violation; the request is
    /// ignored. A band whose swapchain cannot be created is logged and
    /// cleared, so its content is not shown.
    #[cfg(target_os = "android")]
    fn set_band(&mut self, id: SurfaceId, window_id: u64, target: Option<Self::Target>) {
        let band = match target {
            None => None,
            Some(crate::GpuTarget::Window(window)) => {
                match present::WindowSurface::new(
                    &self.instance,
                    &self.adapter,
                    &self.device,
                    window.handle,
                    window.size,
                    window.output,
                    None,
                )
                .map_err(|error| error.to_string())
                .and_then(|swapchain| {
                    surface_control::planes::Band::new(swapchain).map_err(|format| {
                        format!(
                            "a band's RGBA_8888 reader cannot hold the swapchain's {format:?} images"
                        )
                    })
                }) {
                    Ok(band) => Some(band),
                    Err(error) => {
                        tracing::error!(
                            "surface {id:?}: host window {window_id}'s band swapchain: {error}; the band is cleared and its content is not shown"
                        );
                        None
                    }
                }
            }
            Some(_) => {
                contract_violation!(
                    "surface {id:?}: a band presents through a window target; the request is ignored"
                );
                return;
            }
        };
        let Some(planes) = self.planes.get_mut(&id) else {
            contract_violation!(
                "surface {id:?} has no plane system to present bands; the request is ignored"
            );
            return;
        };
        planes.set_band(window_id, band);
    }

    fn destroy_surface(&mut self, id: SurfaceId) {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        if let Some(state) = self.surfaces.get(&id) {
            diag::set_surface(Some(id.raw()));
            let target_bytes = u64::from(state.size.0)
                * u64::from(state.size.1)
                * texel_bytes(state.target.format())
                * (1 + state.parts.len() as u64);
            let scratch_bytes: u64 = state.scratch.values().map(ScratchTarget::bytes).sum();
            let backdrop_bytes: u64 = state
                .backdrop
                .iter()
                .flatten()
                .map(ScratchTarget::bytes)
                .sum();
            let capture_bytes = state.backdrop_bytes();
            let staging_bytes = state.staging_bytes();
            let dropped = state.binds1.len() as u64;
            if dropped > 0 {
                diag::bind_groups_dropped(&self.device, dropped, "destroy");
            }
            for (label, bytes) in [
                ("surface target", target_bytes),
                ("isolation scratch", scratch_bytes),
                ("blend backdrop", backdrop_bytes),
                ("backdrop staging", staging_bytes),
                ("backdrop capture", capture_bytes),
                ("projective image", state.projective_bytes()),
            ] {
                if bytes > 0 {
                    diag::retire(
                        &self.device,
                        diag::RetireArgs {
                            label,
                            class: diag::Class::Target,
                            bytes,
                            used_in_latest_submit: true,
                            reason: "destroy",
                        },
                    );
                }
            }
        }
        diag::set_surface(None);
        // The surface's bindings die on the render thread: a drop that
        // held its producer's last reference posts the retirement onto
        // the producer's own queue, never the channel this thread
        // consumes.
        #[cfg(target_vendor = "apple")]
        if let Some(fast) = &mut self.metal_fast {
            fast.invalidate_target(id);
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(fast) = &mut self.vulkan_fast {
            fast.invalidate_target(id);
        }
        if let Some(state) = self.surfaces.remove(&id) {
            // A backdrop group's chain is registered beside the surface,
            // keyed by it: a group handle that outlives its surface finds
            // no surface to remove it from, so the chains go here.
            for key in state
                .backdrop_groups
                .values()
                .filter_map(|group| group.filter)
            {
                self.release_backdrop_chain(key, "destroy");
            }
        }
        self.core.planes.remove(&id);
        self.core.exports.remove(&id);
        self.core.update_filter_activity(&self.filters);
        self.core.update_producer_wakes();
    }

    /// Validates font data and detects native colour-glyph formats.
    ///
    /// `COLR` fonts render through the colour-glyph lowering; supported
    /// sbix and CBDT/CBLC glyphs are decoded as images at realization.
    fn prepare_font(font: EngineFontData) -> Result<PreparedFont, ResourceError> {
        use skrifa::raw::TableProvider as _;
        let parsed = skrifa::FontRef::from_index(&font.data, font.index)
            .map_err(|e| ResourceError::Font(format!("{e}")))?;
        if parsed.data_for_tag(skrifa::Tag::new(b"SVG ")).is_some() {
            return Err(ResourceError::Unsupported(names::COLOR_FONT));
        }
        let head = parsed
            .head()
            .map_err(|e| ResourceError::Font(format!("head: {e}")))?;
        let units_per_em = head.units_per_em();
        let default_bounds = kurbo::Rect::new(
            f64::from(head.x_min()),
            f64::from(head.y_min()),
            f64::from(head.x_max()),
            f64::from(head.y_max()),
        );
        let has_colr = parsed.colr().is_ok();
        let bitmap = bitmap::BitmapFont::detect(&font.data, font.index)?.map(Arc::new);
        Ok(PreparedFont {
            data: font.data,
            index: font.index,
            units_per_em,
            default_bounds,
            has_colr,
            bitmap,
        })
    }

    fn add_font(&mut self, id: FontId, font: PreparedFont) {
        self.fonts.insert(id.raw(), font.into());
        self.fonts_gen = self.fonts_gen.wrapping_add(1);
    }

    fn add_text_layout(&mut self, id: cherenkov::TextLayoutId, layout: cherenkov::TextLayoutData) {
        self.text_layouts.add(id, layout);
    }

    fn remove_text_layout(&mut self, id: cherenkov::TextLayoutId) {
        self.text_layouts.remove(id);
    }

    fn remove_font(&mut self, id: FontId) {
        self.fonts.remove(&id.raw());
        self.fonts_gen = self.fonts_gen.wrapping_add(1);
        self.bitmaps.retain(|key, _| key.font != id.raw());
        self.images_gen += 1;
        for surface in self.surfaces.values_mut() {
            for content in surface.layers.values_mut() {
                content.invalidate();
            }
        }
        self.atlas.remove_font(id.raw());
    }

    fn set_content(
        &mut self,
        surface: SurfaceId,
        layer: LayerId,
        content: Option<ContentOp>,
    ) -> Option<cherenkov::Picture> {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        let state = core.surfaces.get_mut(&surface)?;
        GpuCore::unbind_producer(
            state,
            &core.device,
            core.images_gen,
            core.atlas.mask_texture_generation(),
            layer,
        );
        state.hosted.remove(&layer);
        match content {
            Some(ContentOp::Replace(list)) => {
                if let Some(content) = state.layers.get_mut(&layer) {
                    Some(content.replace(list))
                } else {
                    state.layers.insert(layer, ContentData::new(list));
                    None
                }
            }
            Some(ContentOp::Update(updates)) => {
                state
                    .layers
                    .get_mut(&layer)
                    .expect("slot update targets a layer without content")
                    .update(updates);
                None
            }
            Some(ContentOp::Edit(edit)) => {
                state
                    .layers
                    .get_mut(&layer)
                    .expect("a structural edit targets a layer without content")
                    .edit(*edit);
                None
            }
            Some(ContentOp::Picture(picture)) => state
                .layers
                .insert(layer, ContentData::picture(picture))
                .map(ContentData::into_picture),
            None => state.layers.remove(&layer).map(ContentData::into_picture),
        }
    }

    fn remove_layer(&mut self, surface: SurfaceId, layer: LayerId) {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        if let Some(state) = core.surfaces.get_mut(&surface) {
            state.layers.remove(&layer);
            state.static_layers.remove(&layer);
            state.projective.remove(&layer);
            state.composed.retain(|key| key.layer != layer);
            state.hosted.remove(&layer);
            GpuCore::unbind_producer(
                state,
                &core.device,
                core.images_gen,
                core.atlas.mask_texture_generation(),
                layer,
            );
        }
    }

    fn image_limits(&self) -> cherenkov::ImageLimits {
        cherenkov::ImageLimits {
            max_dimension: self.max_texture,
            max_bytes: self.config.budget.gpu.0,
            storage: image_storage::limits(self.device.features()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn add_image(&mut self, id: ImageId, image: ImageUpload) -> Result<(), ResourceError> {
        pollster::block_on(self.register_image(id, image))
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    fn add_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> impl core::future::Future<Output = Result<(), ResourceError>> {
        self.register_image(id, image)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn replace_image(&mut self, id: ImageId, image: ImageUpload) -> Result<(), ResourceError> {
        pollster::block_on(self.swap_image(id, image))
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    fn replace_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> impl core::future::Future<Output = Result<(), ResourceError>> {
        self.swap_image(id, image)
    }

    fn samples(&self, surface: SurfaceId, resource: ResourceId) -> bool {
        self.surfaces.get(&surface).is_some_and(|state| {
            state
                .layers
                .values()
                .any(|content| content.references(resource, &self.text_layouts))
        })
    }

    fn remove_image(&mut self, id: ImageId) {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        if let Some(image) = core.images.get(&id.raw()) {
            diag::retire(
                &core.device,
                diag::RetireArgs {
                    label: "image",
                    class: diag::Class::Image,
                    bytes: image.bytes(),
                    used_in_latest_submit: true,
                    reason: "remove_image",
                },
            );
        }
        core.images.remove(&id.raw());
        core.images_gen += 1;
        // #169 A4: drop unsubmitted bind groups holding the removed
        // image's view; submitted encoders keep it until completion.
        let images_gen = core.images_gen;
        let mask_gen = core.atlas.mask_texture_generation();
        for surf in core.surfaces.values_mut() {
            retire_binds1(
                surf,
                &core.device,
                images_gen,
                mask_gen,
                "image removed",
                |key| key.2 == Some(lower::ImageSource::Registered(id.raw())),
            );
            for content in surf.layers.values_mut() {
                content.invalidate();
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "rebuilds every surface's scratch, bindings and buffers in pressure order"
    )]
    fn trim(&mut self, pressure: Pressure) {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        diag::set_phase("trim");
        // TODO(water-rs/waterui#5446): restore idle command-pool reclamation
        // once upstream wgpu ships Vulkan command-pool resource release /
        // `CommandAllocator::free_encoders` trimming.
        core.gpu_cov.trim();
        if core.gpu_cov.arena_generation() != core.bound_arena_gen {
            let atlas = &core.atlas;
            core.bind0 = make_bind0(
                &core.device,
                &core.layout0,
                &EngineBuffers {
                    globals: &core.globals,
                    instances: &core.instances,
                    stops: &core.stops,
                    arena: core.arena_placeholder.as_ref(),
                    image_decode: &core.image_decode,
                },
                atlas,
            );
            core.bound_arena_gen = core.gpu_cov.arena_generation();
            core.glyph_fast_bind0 = None;
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(direct) = &mut core.direct_uploads {
                direct.invalidate_all_bind0();
            }
        }
        if let Some(blur) = &mut core.shadow_blur {
            blur.trim();
        }
        for surf in core.surfaces.values_mut() {
            let scratch_bytes: u64 = surf.scratch.values().map(ScratchTarget::bytes).sum();
            let backdrop_bytes: u64 = surf
                .backdrop
                .iter()
                .flatten()
                .map(ScratchTarget::bytes)
                .sum();
            let capture_bytes = surf.backdrop_bytes();
            let staging_bytes = surf.staging_bytes();
            let dropped = surf.binds1.len() as u64;
            if dropped > 0 {
                diag::bind_groups_dropped(&core.device, dropped, "trim");
            }
            for (label, bytes) in [
                ("isolation scratch", scratch_bytes),
                ("blend backdrop", backdrop_bytes),
                ("backdrop staging", staging_bytes),
                ("backdrop capture", capture_bytes),
                (
                    "coverage depth",
                    surf.coverage_depth
                        .as_ref()
                        .map_or(0, CoverageDepth::resident_bytes),
                ),
            ] {
                if bytes > 0 {
                    diag::retire(
                        &core.device,
                        diag::RetireArgs {
                            label,
                            class: diag::Class::Target,
                            bytes,
                            used_in_latest_submit: true,
                            reason: "trim",
                        },
                    );
                }
            }
            surf.scratch.clear();
            surf.composition = composite::plan::ExecutionPlan::default();
            surf.composition_cache = composite::cache::Cache::default();
            #[cfg(target_vendor = "apple")]
            surf.tile_targets.clear();
            surf.coverage_depth = None;
            surf.backdrop = Default::default();
            surf.backdrop_cleared = Default::default();
            surf.staging = Default::default();
            surf.staging_bind = Default::default();
            for state in surf.backdrop_groups.values_mut() {
                state.truncate(0);
            }
            // The bind groups' views died with the textures.
            surf.binds1.clear();
            surf.painter_replays.clear();
            surf.bind_gen += 1;
            // Local images the latest frame did not compose are optional;
            // under critical pressure every one goes and is realized again
            // when next drawn.
            let critical = pressure == Pressure::Critical;
            if critical {
                surf.composed.clear();
            }
            let composed = &surf.composed;
            let mut bytes = 0;
            for (layer, entries) in &mut surf.projective {
                entries.retain(|e| {
                    let keep = composed.contains(&e.local_key(*layer));
                    if !keep {
                        bytes += e.bytes();
                    }
                    keep
                });
            }
            surf.projective.retain(|_, entries| !entries.is_empty());
            if bytes > 0 {
                diag::retire(
                    &core.device,
                    diag::RetireArgs {
                        label: "projective image",
                        class: diag::Class::Target,
                        bytes,
                        used_in_latest_submit: true,
                        reason: "trim",
                    },
                );
            }
        }
        let filter_bytes = self.filters.trim();
        if filter_bytes > 0 {
            diag::retire(
                &core.device,
                diag::RetireArgs {
                    label: "filter targets",
                    class: diag::Class::Target,
                    bytes: filter_bytes,
                    used_in_latest_submit: true,
                    reason: "trim",
                },
            );
        }
        // The commit batch's reusable lists are the same kind of
        // retained scratch: a trimmed engine keeps none of their peak
        // capacity, and the next commit regrows them as needed (#2711).
        core.commit_writes = glyph::CellWrites::default();
        if pressure != Pressure::Critical {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            purge_android_allocator();
            return;
        }
        core.atlas.clear();
        core.bitmaps.clear();
        core.images_gen += 1;
        for font in core.fonts.values() {
            font.colr.borrow_mut().clear();
            font.clear_bounds();
        }
        for surf in core.surfaces.values_mut() {
            for content in surf.layers.values_mut() {
                content.trim();
            }
            surf.static_layers.clear();
            surf.plan = planes::Plan::default();
            surf.plan_dirty = surf.promotes;
            surf.frame.instances.shrink_to_fit();
            surf.direct_reserve_floor = 0;
            surf.frame.compact_glyphs.shrink_to_fit();
            surf.frame.stops.shrink_to_fit();
            surf.frame.passes.shrink_to_fit();
            surf.raster_scratch = path::EmitScratch::new();
        }
        core.uploads = upload::Uploads::default();
        let initial_instances = size_of::<instance::Instance>() as u64 * 16;
        diag::grow(
            &core.device,
            "instances",
            diag::Class::Buffer,
            core.instances.size(),
            initial_instances,
            0,
            true,
        );
        diag::grow(
            &core.device,
            "stops",
            diag::Class::Buffer,
            core.stops.size(),
            32 * 16,
            0,
            true,
        );
        diag::grow(
            &core.device,
            "globals",
            diag::Class::Buffer,
            core.globals.size(),
            16,
            0,
            true,
        );
        let use_storage = core.shader_delivery.uses_storage_buffers();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(direct) = &mut core.direct_uploads {
            *direct = upload::DirectUploads::new(&core.device, initial_instances, 32 * 16, 256);
            let (inst_buf, stop_buf, glob_buf) = direct.initial_buffers();
            core.instances = FrameTable::Storage(inst_buf);
            core.stops = FrameTable::Storage(stop_buf);
            core.globals = glob_buf;
            core.direct_bindings_synced = true;
        } else {
            core.instances =
                FrameTable::new(&core.device, "instances", initial_instances, use_storage);
            core.stops = FrameTable::new(&core.device, "stops", 32 * 16, use_storage);
            core.globals = core.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("globals"),
                // One 256-byte stride slot: a single pass's Globals entry.
                size: 256,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            core.instances =
                FrameTable::new(&core.device, "instances", initial_instances, use_storage);
            core.stops = FrameTable::new(&core.device, "stops", 32 * 16, use_storage);
            core.globals = core.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("globals"),
                // One 256-byte stride slot: a single pass's Globals entry.
                size: 256,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        core.bound_instance_size = core.instances.size();
        #[cfg(all(unix, not(target_vendor = "apple")))]
        {
            core.frame_tables_gen = core.frame_tables_gen.wrapping_add(1);
        }
        core.bound_stop_size = core.stops.size();
        core.bound_globals_size = core.globals.size();
        let atlas = &core.atlas;
        diag::bind_groups_dropped(&core.device, 1, "trim");
        core.bind0 = make_bind0(
            &core.device,
            &core.layout0,
            &EngineBuffers {
                globals: &core.globals,
                instances: &core.instances,
                stops: &core.stops,
                arena: core.gpu_cov.arena().or(core.arena_placeholder.as_ref()),
                image_decode: &core.image_decode,
            },
            atlas,
        );
        core.bound_atlas = atlas.generation();
        core.bound_arena_gen = core.gpu_cov.arena_generation();
        core.glyph_fast_bind0 = None;
        #[cfg(all(unix, not(target_vendor = "apple")))]
        purge_android_allocator();
        diag::set_phase("render");
    }

    fn owned_animations(&self, surface: SurfaceId) -> &[LayerId] {
        self.core
            .planes
            .get(&surface)
            .map_or(&[], |planes| planes::SystemPlanes::owned_animations(planes))
    }

    fn idle_release_deadline(&self) -> Option<cherenkov::Instant> {
        self.core.gpu_cov.idle_deadline(self.core.scratch_idle)
    }

    fn release_idle(&mut self, now: cherenkov::Instant) {
        let core = &mut self.core;
        // The last submission that used the scratch still holds it until the
        // device triages completed submissions, which otherwise waits for the
        // next submit: an idle renderer would keep the memory it released.
        if core.gpu_cov.release_idle(now, core.scratch_idle)
            && let Err(error) = core.device.poll(wgpu::PollType::Poll)
        {
            tracing::error!(%error, "releasing idle coverage scratch failed");
        }
    }

    fn memory(&self) -> MemoryUsage {
        let mut shared = projective::Memory::default();
        let glyph_cache =
            self.atlas.cpu_bytes() + self.fonts.values().map(FontData::bounds_bytes).sum::<u64>();
        let cpu = glyph_cache
            + self
                .planes
                .values()
                .map(planes::SystemPlanes::cpu_bytes)
                .sum::<u64>()
            + self.gpu_cov.cpu_bytes()
            + self.commit_writes.heap_bytes()
            + self
                .surfaces
                .values()
                .map(|surface| surface.lowering_bytes(&mut shared))
                .sum::<u64>()
            + self
                .surfaces
                .values()
                .flat_map(|surface| surface.painter_replays.values())
                .map(|replays| {
                    (replays.capacity() * std::mem::size_of::<PainterReplay>()
                        + replays
                            .iter()
                            .map(|replay| {
                                replay.ranges.capacity()
                                    * std::mem::size_of::<(ShaderVariant, std::ops::Range<u32>)>()
                            })
                            .sum::<usize>()) as u64
                })
                .sum::<u64>();
        MemoryUsage {
            cpu: cherenkov::Bytes(cpu),
            glyph_cache: cherenkov::Bytes(glyph_cache),
            ..self.core.gpu_memory(&self.filters)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn render(
        &mut self,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> Result<FrameRedraw, RenderError> {
        let _diag_guard = diag::Guard::scope(self.core.diag.as_ref());
        diag::set_phase("render");
        diag::frame_boundary(&self.core.device, frame.id.get(), true, false);
        let outcome =
            self.core
                .render_inner(&mut self.filters, &self.filter_pipelines, frame, stats);
        diag::frame_boundary(&self.core.device, frame.id.get(), false, outcome.is_ok());
        outcome
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn render(
        &mut self,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> Result<FrameRedraw, RenderError> {
        let _diag_guard = diag::Guard::scope(self.core.diag.as_ref());
        diag::set_phase("render");
        diag::frame_boundary(&self.core.device, frame.id.get(), true, false);
        let outcome = self
            .core
            .render_inner(&mut self.filters, &self.filter_pipelines, frame, stats)
            .await;
        diag::frame_boundary(&self.core.device, frame.id.get(), false, outcome.is_ok());
        outcome
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn begin_finish_timings_draws(&mut self) -> Option<cherenkov::BlockingWait> {
        let mut waits: Vec<(wgpu::SubmissionIndex, &'static str)> = Vec::new();
        if let Some(last) = self
            .pending_queries
            .back()
            .and_then(|p| p.submission.clone())
        {
            waits.push((last, "timestamp draws"));
        }
        #[cfg(target_vendor = "apple")]
        if let Some(last) = self
            .metal_fast
            .as_ref()
            .and_then(metal_fast::MetalFastPass::last_submission)
        {
            waits.push((last, "fast timestamp draws"));
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(last) = self
            .vulkan_fast
            .as_ref()
            .and_then(vulkan_fast::VulkanFastPass::last_submission)
        {
            waits.push((last, "fast timestamp draws"));
        }
        if waits.is_empty() {
            return None;
        }
        let device = self.device.clone();
        let queue = self.queue.clone();
        let tracker = Arc::clone(&self.tracker);
        let wait_timeout = self.wait_timeout;
        let diag = self.diag.clone();
        Some(Box::new(move || {
            let _diag_guard = diag::Guard::scope(diag.as_ref());
            for (submission, what) in waits {
                wait_submission(&device, &queue, &tracker, wait_timeout, &submission, what)?;
            }
            Ok(())
        }))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_timings_draws_done(
        &mut self,
    ) -> Result<Option<cherenkov::BlockingWait>, RenderError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        self.drain_timestamps();
        if !self.pending_queries.is_empty() {
            return Err(RenderError::Readback(
                "timestamp draws: the completion callback did not run after the wait".into(),
            ));
        }
        let Some(last) = self
            .pending_timestamps
            .back()
            .and_then(|p| p.submission.clone())
        else {
            return Ok(None);
        };
        for pending in &mut self.pending_timestamps {
            pending.request_map();
        }
        let device = self.device.clone();
        let queue = self.queue.clone();
        let tracker = Arc::clone(&self.tracker);
        let wait_timeout = self.wait_timeout;
        let diag = self.diag.clone();
        Ok(Some(Box::new(move || {
            let _diag_guard = diag::Guard::scope(diag.as_ref());
            wait_submission(
                &device,
                &queue,
                &tracker,
                wait_timeout,
                &last,
                "timestamp resolve",
            )
        })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn collect_timings(&mut self) -> Result<Vec<FrameTiming>, RenderError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        self.drain_timestamps();
        if self.pending_timestamps.is_empty() {
            let mut out = std::mem::take(&mut self.timings);
            out.sort_by_key(|t| t.frame.get());
            Ok(out)
        } else {
            Err(RenderError::Readback(
                "timestamp resolve: the map callback did not run after the wait".into(),
            ))
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn finish_timings(&mut self) -> Result<Vec<FrameTiming>, RenderError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        // Tooling may wait; the frame path only polls. First complete draws
        // so their resolves can be encoded, then complete the resolve copies.
        if let Some(last) = self.pending_queries.back().map(|p| p.submission.clone()) {
            self.wait(last, "timestamp draws").await?;
        }
        self.drain_timestamps();
        if !self.pending_queries.is_empty() {
            return Err(RenderError::Readback(
                "timestamp draws: the completion callback did not run after the wait".into(),
            ));
        }
        if let Some(last) = self.pending_timestamps.back().map(|p| p.submission.clone()) {
            for pending in &mut self.pending_timestamps {
                pending.request_map();
            }
            self.wait(last, "timestamp resolve").await?;
            self.drain_timestamps();
        }
        if self.pending_timestamps.is_empty() {
            Ok(std::mem::take(&mut self.timings))
        } else {
            Err(RenderError::Readback(
                "timestamp resolve: the map callback did not run after the wait".into(),
            ))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_readback(&mut self, surface: SurfaceId) -> Result<PendingGpuReadback, RenderError> {
        let core = &mut self.core;
        let _diag_guard = diag::Guard::scope(core.diag.as_ref());
        let Some(state) = core.surfaces.get_mut(&surface) else {
            return Err(RenderError::Readback("unknown surface".into()));
        };
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if state.fast_pass == FastPassState::Ready {
            state.fast_pass = FastPassState::NeedsTransition;
        }
        let state = &*state;
        let (w, h) = state.size;
        let format = state.format;
        let storage = state.storage_space;
        diag::set_surface(Some(surface.raw()));
        diag::set_phase("readback");
        let bytes_per_row = readback_pitch(format, w);
        let buf = core.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(bytes_per_row) * u64::from(h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        diag::create(&core.device, "readback", buf.size());
        let mut encoder = core
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &state.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let submission = core
            .queue
            .submit([encoder.finish()])
            .expect("non-empty native submission returns a SubmissionIndex");
        track_submission(&core.queue, &core.tracker);
        diag::submit(&core.device, &core.queue, "readback");
        tracing::trace!(?surface, ?submission, "readback submitted");
        let (tx, rx) = std::sync::mpsc::channel();
        buf.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        diag::map(&core.device, "the pixel readback", 0);
        diag::set_surface(None);
        diag::set_phase("render");
        Ok(PendingGpuReadback {
            device: core.device.clone(),
            queue: core.queue.clone(),
            tracker: Arc::clone(&core.tracker),
            wait_timeout: core.wait_timeout,
            diag: core.diag.clone(),
            size: (w, h),
            format,
            storage,
            bytes_per_row,
            buf,
            submission,
            rx,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_readback(pending: PendingGpuReadback) -> Result<Readback, RenderError> {
        let _diag_guard = diag::Guard::scope(pending.diag.as_ref());
        wait_submission(
            &pending.device,
            &pending.queue,
            &pending.tracker,
            pending.wait_timeout,
            &pending.submission,
            "the pixel readback",
        )?;
        match pending.rx.try_recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(RenderError::Readback(format!(
                    "the pixel readback: map failed: {e}"
                )));
            }
            Err(_) => {
                return Err(RenderError::Readback(
                    "the pixel readback: the map callback did not run after the wait".into(),
                ));
            }
        }
        let slice = pending.buf.slice(..);
        let data = slice
            .get_mapped_range()
            .expect("buffer range is mapped and not overlapping");
        let pixels = decode_readback(
            &data,
            (pending.format, pending.storage),
            pending.size,
            pending.bytes_per_row,
        );
        drop(data);
        pending.buf.unmap();
        diag::retire(
            &pending.device,
            diag::RetireArgs {
                label: "readback",
                class: diag::Class::MapBuffer,
                bytes: pending.buf.size(),
                used_in_latest_submit: true,
                reason: "readback done",
            },
        );
        Ok(Readback {
            width: pending.size.0,
            height: pending.size.1,
            pixels,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_pending_resources(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        self.poll_pending_shaders()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wait_pending_resources(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        self.wait_pending_shaders()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pending_resources(&self) -> Vec<ResourceId> {
        self.pending_shaders.keys().copied().collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn watch_pending_resource(&self, resource: ResourceId, waker: cherenkov::CompletionWaker) {
        if let Some(pending) = self.pending_shaders.get(&resource) {
            pending.wakes.watch(&waker, &pending.ready);
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn readback(&mut self, surface: SurfaceId) -> Result<Readback, RenderError> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        let Some(state) = self.surfaces.get(&surface) else {
            return Err(RenderError::Readback("unknown surface".into()));
        };
        let (w, h) = state.size;
        let format = state.format;
        let storage = state.storage_space;
        diag::set_surface(Some(surface.raw()));
        diag::set_phase("readback");
        let bytes_per_row = readback_pitch(format, w);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(bytes_per_row) * u64::from(h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        diag::create(&self.device, "readback", buf.size());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &state.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.queue.submit([encoder.finish()]);
        track_submission(&self.queue, &self.tracker);
        diag::submit(&self.device, &self.queue, "readback");
        tracing::trace!(?surface, ?submission, "readback submitted");
        let slice = buf.slice(..);
        self.map_read(slice, submission, "the pixel readback")
            .await?;
        let data = slice
            .get_mapped_range()
            .expect("buffer range is mapped and not overlapping");
        let pixels = decode_readback(&data, (format, storage), (w, h), bytes_per_row);
        drop(data);
        buf.unmap();
        diag::retire(
            &self.device,
            diag::RetireArgs {
                label: "readback",
                class: diag::Class::MapBuffer,
                bytes: buf.size(),
                used_in_latest_submit: true,
                reason: "readback done",
            },
        );
        diag::set_surface(None);
        diag::set_phase("render");
        Ok(Readback {
            width: w,
            height: h,
            pixels,
        })
    }

    /// The release queued by a retirement rides its own submission, so
    /// an idle engine still releases the frame's lease at once (#1691).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn submit_native_releases(&mut self) {
        self.flush_native_releases();
    }

    /// This platform keeps no native-release queue — retirements queue
    /// nothing to submit.
    #[cfg(not(all(unix, not(target_vendor = "apple"))))]
    fn submit_native_releases(&mut self) {}
}

/// The queue's retirement frontier as the engine sees it. Every
/// `on_submitted_work_done` callback the engine registers retires one
/// submission in flight order, so the count and the latest recorded
/// submission describe what the GPU has provably finished — the progress
/// signal every native wait reads between windows to tell a queue that is
/// merely slow (still retiring) from one that is stuck.
#[derive(Default)]
struct SubmissionTracker {
    retired_count: AtomicU64,
}

impl SubmissionTracker {
    /// Records one retired submission. Runs inside
    /// `on_submitted_work_done`, which the queue fires in submission order.
    fn retire(&self) {
        self.retired_count.fetch_add(1, Ordering::Release);
    }

    /// Submissions the queue has provably retired so far; only native
    /// waits read the frontier.
    #[cfg(not(target_arch = "wasm32"))]
    fn retired(&self) -> u64 {
        self.retired_count.load(Ordering::Acquire)
    }
}

/// One bounded window of a native GPU wait, repeated until completion or
/// deadlock. The window is a deadline on GPU *progress*, not on the wait
/// itself: a queue that retires any submission inside a window is still
/// draining — the case of a slow adapter such as a CI runner's software
/// rasterizer — so the wait warns once and opens another window; a whole
/// window with zero retirements is a wedged queue and the wait fails as
/// [`RenderError::Timeout`]. Any other poll error means the device is gone
/// and surfaces as [`RenderError::DeviceLost`].
///
/// `poll` performs one `timeout`-bounded device wait; `completed` reads the
/// retirement frontier. `awaited` appears only in diagnostics, so the
/// decision is testable without a device.
#[cfg(not(target_arch = "wasm32"))]
fn wait_with_progress<I: std::fmt::Debug>(
    what: &'static str,
    timeout: Duration,
    awaited: &I,
    mut poll: impl FnMut() -> Result<wgpu::PollStatus, wgpu::PollError>,
    mut completed: impl FnMut() -> u64,
) -> Result<(), RenderError> {
    let start = Instant::now();
    let mut retired = completed();
    loop {
        match poll() {
            Ok(status) => {
                tracing::trace!(
                    what,
                    ?status,
                    wait_ms = start.elapsed().as_secs_f64() * 1e3,
                    "waited"
                );
                return Ok(());
            }
            Err(wgpu::PollError::Timeout) => {
                let now = completed();
                if now == retired {
                    let elapsed = start.elapsed();
                    tracing::error!(
                        what,
                        ?elapsed,
                        ?awaited,
                        "GPU wait timed out — no submission retired in the window"
                    );
                    return Err(RenderError::Timeout { what, timeout });
                }
                tracing::warn!(
                    what,
                    elapsed = ?start.elapsed(),
                    ?awaited,
                    retired_before = retired,
                    retired_after = now,
                    "GPU wait exceeds the warn window — still draining"
                );
                retired = now;
            }
            Err(e) => {
                tracing::error!(what, %e, "GPU wait failed");
                return Err(RenderError::DeviceLost);
            }
        }
    }
}

/// Registers the retirement bump for `submission` — one callback per
/// submission, fired in submission order, keeps `tracker`'s frontier
/// honest. Called for every submission the engine makes; takes the queue
/// and tracker by field so callers inside `&mut self` borrows elsewhere
/// stay field-disjoint.
fn track_submission(queue: &wgpu::Queue, tracker: &Arc<SubmissionTracker>) {
    let tracker = Arc::clone(tracker);
    queue.on_submitted_work_done(move || {
        tracker.retire();
    });
}

impl GpuCore {
    const fn target_size(&self, target: &GpuTarget) -> Result<(u32, u32), SurfaceError> {
        let size = match target {
            GpuTarget::Offscreen(offscreen) => offscreen.size,
            GpuTarget::Window(window) => window.size,
            GpuTarget::Texture(texture) => texture.size,
            #[cfg(target_os = "android")]
            GpuTarget::SurfaceControl(target) => target.size(),
            #[cfg(target_os = "linux")]
            GpuTarget::Dmabuf(target) => target.size(),
            #[cfg(target_arch = "wasm32")]
            GpuTarget::Dom(target) => target.size(),
        };
        if size.0 == 0 || size.1 == 0 {
            return Err(SurfaceError::ZeroSize);
        }
        if size.0 > self.max_texture || size.1 > self.max_texture {
            return Err(SurfaceError::TooLarge {
                width: size.0,
                height: size.1,
                max: self.max_texture,
            });
        }
        Ok(size)
    }

    /// Realizes surface `id` under a `SurfaceControlTarget`'s parent and
    /// returns its refresh range.
    #[cfg(target_os = "android")]
    fn surface_control(
        &mut self,
        id: SurfaceId,
        target: &crate::interop::android::SurfaceControlTarget,
        waker: cherenkov::CompletionWaker,
    ) -> Result<cherenkov::FrameRate, SurfaceError> {
        // The context is built on first need (#170); a surface-control
        // target needs it now — planes import frame buffers natively.
        self.ensure_native();
        let native = self.native.as_ref().ok_or_else(|| {
            SurfaceError::UnsupportedTarget(format!(
                "surface control: {}",
                self.native_error
                    .as_deref()
                    .unwrap_or("the device has no Vulkan external-memory support")
            ))
        })?;
        let system = surface_control::planes::Planes::new(
            native.shared.clone(),
            std::sync::Arc::clone(&self.submit_lock),
            target,
            waker,
        )?;
        self.planes.insert(id, system);
        self.presenter.get_or_insert_with(|| {
            present::Presenter::with_cache(
                &self.device,
                self.shader_delivery,
                self.pipeline_cache.clone(),
            )
        });
        Ok(target.refresh)
    }

    /// Realizes surface `id` under a `DomTarget`'s element and returns its
    /// refresh range.
    #[cfg(target_arch = "wasm32")]
    fn dom_planes(
        &mut self,
        id: SurfaceId,
        target: &crate::interop::web::DomTarget,
    ) -> Result<cherenkov::FrameRate, SurfaceError> {
        let system =
            planes::web::DomPlanes::new(&self.instance, &self.adapter, &self.device, target)?;
        self.planes.insert(id, system);
        self.presenter.get_or_insert_with(|| {
            present::Presenter::with_cache(
                &self.device,
                self.shader_delivery,
                self.pipeline_cache.clone(),
            )
        });
        Ok(target.refresh)
    }

    /// Realizes surface `id`'s bounded pool of exportable dma-buf images
    /// and returns its refresh vote (#1687).
    #[cfg(target_os = "linux")]
    fn dmabuf_export(
        &mut self,
        id: SurfaceId,
        target: &crate::interop::dmabuf::DmabufTarget,
    ) -> Result<cherenkov::FrameRate, SurfaceError> {
        // The native context is built on first need (#170); the pool
        // allocates images and exports their memory through it.
        self.ensure_native();
        let native = self.native.as_ref().ok_or_else(|| {
            SurfaceError::UnsupportedTarget(format!(
                "dma-buf export: {}",
                self.native_error
                    .as_deref()
                    .unwrap_or("the device has no Vulkan external-memory support")
            ))
        })?;
        let pool = dmabuf_export::Pool::new(
            &native.shared,
            std::sync::Arc::clone(&self.submit_lock),
            target,
        )?;
        self.exports.insert(id, pool);
        self.presenter.get_or_insert_with(|| {
            present::Presenter::with_cache(
                &self.device,
                self.shader_delivery,
                self.pipeline_cache.clone(),
            )
        });
        Ok(target.refresh)
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "the frame pipeline: lowers, uploads, encodes and presents in one pass"
    )]
    async fn render_inner(
        &mut self,
        filters: &mut filter::Registry,
        filter_pipelines: &std::rc::Rc<filtrate::PipelineCache>,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> Result<FrameRedraw, RenderError> {
        let instant = frame.time.instant();
        let origin = *self.origin.get_or_insert(instant);
        self.frame_count += 1;
        // Resolve completed timestamp queries in batches rather than per frame
        // so ordinary frames pay neither a separate blit submission nor a
        // trailing `resolve_query_set` stall before completion.
        let flush_queries = self.pending_queries.len() >= TIMESTAMP_BATCH_FLUSH
            || (self.query_pool.is_empty() && !self.pending_queries.is_empty());
        #[cfg(target_vendor = "apple")]
        let flush_fast = self
            .metal_fast
            .as_ref()
            .is_some_and(|fast| fast.pending_len() >= TIMESTAMP_BATCH_FLUSH);
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let flush_fast = self
            .vulkan_fast
            .as_ref()
            .is_some_and(|fast| fast.pending_len() >= TIMESTAMP_BATCH_FLUSH);
        #[cfg(not(unix))]
        let flush_fast = false;
        if flush_queries || !self.pending_timestamps.is_empty() || flush_fast {
            self.drain_timestamps_inner(flush_queries);
        }
        self.plane_only.clear();
        let (prepared, prepared_seconds) = if <planes::Platform as planes::Compositor>::CAPTURES {
            let t_prepare = Instant::now();
            let prepared = self.prepare_plane_content(frame)?;
            (prepared, t_prepare.elapsed().as_secs_f64())
        } else {
            (FxHashMap::default(), 0.0)
        };
        stats.phases.lower_seconds = prepared_seconds;
        for sf in frame.surfaces {
            self.observe_static(sf)?;
        }
        let single_dirty: [&SurfaceFrame<'_>; 1];
        let mut many_dirty: Vec<&SurfaceFrame<'_>>;
        let dirty: &[&SurfaceFrame<'_>] = if let [sf] = frame.surfaces {
            let surf = &self.surfaces[&sf.id];
            let needs_draw = sf.changed || self.wants_redraw(filters, surf);
            if needs_draw {
                if !prepared.contains_key(&sf.id) && self.plane_only_frames(filters, sf) {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                    &[]
                } else {
                    single_dirty = [sf];
                    &single_dirty
                }
            } else {
                many_dirty = Vec::new();
                self.include_ready_planes(frame, &mut many_dirty);
                if let [sf] = many_dirty.as_slice()
                    && !prepared.contains_key(&sf.id)
                    && self.plane_only_frames(filters, sf)
                {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                    many_dirty.clear();
                }
                &many_dirty
            }
        } else {
            many_dirty = frame
                .surfaces
                .iter()
                .filter(|sf| sf.changed || self.wants_redraw(filters, &self.surfaces[&sf.id]))
                .collect();
            self.include_ready_planes(frame, &mut many_dirty);
            // A surface whose only change is new external frames on layers
            // its committed plan promotes presents them through the planes
            // alone — no lowering, no draws, no part blit (#90). Any other
            // change takes the full render path. The admission lives in
            // `self.plane_only`, rebuilt per render, so it can never outlive
            // the frame that made it.
            let mut full = 0;
            for i in 0..many_dirty.len() {
                let sf = many_dirty[i];
                if !prepared.contains_key(&sf.id) && self.plane_only_frames(filters, sf) {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                } else {
                    many_dirty[full] = sf;
                    full += 1;
                }
            }
            many_dirty.truncate(full);
            &many_dirty
        };
        if dirty.is_empty() {
            self.drain_timestamps();
            diag::set_phase("present");
            return self.present_windows(frame);
        }
        let timing = self.filter_timing(frame, origin);
        self.frame_pass_count = 0;
        self.frame_submission = None;
        self.pass_meta.clear();
        #[cfg(unix)]
        {
            self.fast_ts = None;
        }
        // Produce, then plan, then lower and encode: a rendered
        // producer's new ring frame must be its current frame before
        // `ready_planes`/`lower_content` build this frame's plane
        // candidates, and one render serves every dirty surface.
        self.render_producers(dirty, frame.time).await?;
        // Lower every dirty surface first: the GPU timestamp bracket must
        // start after CPU lowering (rasters, uploads) so it measures GPU
        // work only. Instances, stops and globals are appended frame-wide
        // at per-surface bases so a later surface's upload can't clobber
        // an earlier one before it is encoded.
        // Take the states out so the lowering workers own them.
        let t_lower = Instant::now();
        let mut inputs = std::mem::take(&mut self.inputs_scratch);
        inputs.clear();
        inputs.extend(dirty.iter().map(|sf| self.projective_inputs(filters, sf)));
        let mut pending = std::mem::take(&mut self.pending_scratch);
        pending.clear();
        pending.extend(dirty.iter().map(|id| {
            self.surfaces
                .remove(&id.id)
                .expect("dirty surface must exist")
        }));
        let mut results = std::mem::take(&mut self.results_scratch);
        results.clear();
        diag::set_phase("lower");
        self.lower_all(
            filters,
            &mut pending,
            dirty,
            &mut inputs,
            prepared,
            &mut results,
        );
        // GPU coverage generations count once per commit, wherever the
        // entry landed (water-rs/waterui#3081).
        stats.paths_rasterized += self.gpu_cov.generated();
        #[expect(
            clippy::iter_with_drain,
            reason = "reuses `pending_scratch` heap capacity across frames"
        )]
        for (id, mut surf) in dirty.iter().zip(pending.drain(..)) {
            surf.plane_resources = (self.images_gen, self.image_replacements, surf.interop);
            self.surfaces.insert(id.id, surf);
        }
        self.pending_scratch = pending;
        self.inputs_scratch = inputs;
        let mut inst_base = 0u32;
        let mut stop_base = 0u32;
        let mut globals_base = 0u32;
        let mut result = Ok(());
        #[expect(
            clippy::iter_with_drain,
            reason = "reuses `results_scratch` heap capacity across frames"
        )]
        for (sf, lowered) in dirty.iter().zip(results.drain(..)) {
            let id = sf.id;
            result = self.lower_surface(
                filters,
                id,
                stats,
                inst_base,
                stop_base,
                globals_base,
                lowered,
            );
            if result.is_err() {
                break;
            }
            if let Some(surf) = self.surfaces.get(&id) {
                inst_base += u32::try_from(surf.frame.instances.len()).unwrap_or(u32::MAX);
                stop_base += u32::try_from(surf.frame.stops.len()).unwrap_or(u32::MAX);
                globals_base += u32::try_from(surf.frame.passes.len())
                    .unwrap_or(u32::MAX)
                    .saturating_add(surf.frame.reduce_slots());
            }
        }
        results.clear();
        self.results_scratch = results;
        let wait = stats.phases.wait_seconds;
        if result.is_ok() {
            result = self.upload_frame(dirty, stats).await;
        }
        for sf in dirty {
            if let Some(surf) = self.surfaces.get_mut(&sf.id) {
                surf.uploaded_instances =
                    u32::try_from(surf.frame.instances.len()).unwrap_or(u32::MAX);
            }
        }
        stats.phases.lower_seconds =
            prepared_seconds + t_lower.elapsed().as_secs_f64() - (stats.phases.wait_seconds - wait);
        tracing::debug!(
            surfaces = dirty.len(),
            lower_ms = stats.phases.lower_seconds * 1e3,
            ok = result.is_ok(),
            "frame lowered"
        );
        if result.is_ok() {
            self.update_producer_wakes();
            for sf in dirty {
                self.render_shaders(
                    sf.id,
                    frame
                        .time
                        .instant()
                        .saturating_duration_since(origin)
                        .as_secs_f32(),
                )?;
                self.prepare_filters(filters, filter_pipelines, sf.id)
                    .await?;
                // wasm cannot create pipelines inside encode — the
                // variant-3 cells a union or outer-band member needs, and
                // the effect pipelines built on first use, are prepared
                // here, once the frame is lowered.
                #[cfg(target_arch = "wasm32")]
                self.prepare_lazy_pipelines(sf.id).await?;
            }
            diag::set_phase("encode");
            let t = Instant::now();
            for sf in dirty {
                let count = self.frame_pass_count;
                let meta = self.pass_meta.len();
                if let Err(error) = self.encode_surface(
                    filters,
                    filter_pipelines,
                    sf.id,
                    frame.id,
                    timing,
                    stats,
                    false,
                ) {
                    self.frame_pass_count = count;
                    self.pass_meta.truncate(meta);
                    result = Err(error);
                    break;
                }
                self.finish_projective(sf.id);
                let surface = self.surfaces.get_mut(&sf.id).expect("rendered surface");
                #[cfg(target_os = "android")]
                {
                    surface.present_generation += 1;
                }
                surface.present_pending = surface.window.is_some()
                    || surface.promotes
                    || self.exports.contains_key(&sf.id);
            }
            let mut query_complete: Option<Arc<AtomicU8>> = None;
            if self.timestamps && self.frame_pass_count > 0 && self.query_set.is_some() {
                diag::set_phase("timestamps");
                let t = Instant::now();
                let complete = self
                    .ready_flags
                    .pop()
                    .unwrap_or_else(|| Arc::new(AtomicU8::new(0)));
                complete.store(0, Ordering::Relaxed);
                let query_set = self.query_set.take().expect("a timed frame owns queries");
                let submission = self.frame_submission.clone();
                self.pending_queries.push_back(PendingQueries {
                    frame: frame.id,
                    submission,
                    query_set,
                    base: self.query_base,
                    capacity: self.query_capacity,
                    count: 2 * self.frame_pass_count,
                    meta: std::mem::take(&mut self.pass_meta),
                    complete: Arc::clone(&complete),
                });
                query_complete = Some(complete);
                stats.phases.stamp_seconds += t.elapsed().as_secs_f64();
            }
            #[cfg(not(target_arch = "wasm32"))]
            let tracked = if let Some(direct) = &mut self.direct_uploads
                && direct.has_written()
                && let Some(submission) = self.frame_submission.clone()
            {
                let tracker = Arc::clone(&self.tracker);
                let q_flag = query_complete.clone();
                direct.submitted(
                    &self.queue,
                    submission,
                    Some(move || {
                        tracker.retire();
                        if let Some(flag) = q_flag {
                            flag.store(1, Ordering::Release);
                        }
                    }),
                )
            } else {
                false
            };
            #[cfg(target_arch = "wasm32")]
            let tracked = false;
            if !tracked && let Some(q_flag) = query_complete {
                self.queue.on_submitted_work_done(move || {
                    q_flag.store(1, Ordering::Release);
                });
            }
            if result.is_ok() {
                self.finish_picture_coverage();
            }
            self.evict_projective(filters, 0, 0);
            // Set once the encode has consumed the filters' redraw
            // requests (`SurfaceWakes::set`).
            self.update_filter_activity(filters);
            #[cfg(not(target_arch = "wasm32"))]
            if filters.has_preparing() {
                stats.filters_pending = stats
                    .filters_pending
                    .max(self.count_pending_filters(filters, frame.surfaces));
            }
            stats.phases.encode_seconds = t.elapsed().as_secs_f64();
            stats.frame = Some(frame.id);
            self.evict_dead_mask_textures();
        }
        result?;
        diag::set_phase("present");
        let mut redraw = self.present_windows(frame)?;
        self.request_redraw(filters, &mut redraw);
        Ok(redraw)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::too_many_lines,
        reason = "the frame pipeline: lowers, uploads, encodes and presents in one pass"
    )]
    fn render_inner(
        &mut self,
        filters: &mut filter::Registry,
        filter_pipelines: &std::rc::Rc<filtrate::PipelineCache>,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> Result<FrameRedraw, RenderError> {
        let instant = frame.time.instant();
        let origin = *self.origin.get_or_insert(instant);
        self.frame_count += 1;
        // Resolve completed timestamp queries in batches rather than per frame
        // so ordinary frames pay neither a separate blit submission nor a
        // trailing `resolve_query_set` stall before completion.
        let flush_queries = self.pending_queries.len() >= TIMESTAMP_BATCH_FLUSH
            || (self.query_pool.is_empty() && !self.pending_queries.is_empty());
        #[cfg(target_vendor = "apple")]
        let flush_fast = self
            .metal_fast
            .as_ref()
            .is_some_and(|fast| fast.pending_len() >= TIMESTAMP_BATCH_FLUSH);
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let flush_fast = self
            .vulkan_fast
            .as_ref()
            .is_some_and(|fast| fast.pending_len() >= TIMESTAMP_BATCH_FLUSH);
        #[cfg(not(unix))]
        let flush_fast = false;
        if flush_queries || !self.pending_timestamps.is_empty() || flush_fast {
            self.drain_timestamps_inner(flush_queries);
        }
        filters.poll_preparing(&self.pipeline_cache);
        #[cfg(all(unix, not(target_vendor = "apple")))]
        self.flush_native_releases();
        self.plane_only.clear();
        let (prepared, prepared_seconds) = if <planes::Platform as planes::Compositor>::CAPTURES {
            let t_prepare = Instant::now();
            let prepared = self.prepare_plane_content(frame)?;
            (prepared, t_prepare.elapsed().as_secs_f64())
        } else {
            (FxHashMap::default(), 0.0)
        };
        stats.phases.lower_seconds = prepared_seconds;
        for sf in frame.surfaces {
            self.observe_static(sf)?;
        }
        let single_dirty: [&SurfaceFrame<'_>; 1];
        let mut many_dirty: Vec<&SurfaceFrame<'_>>;
        let dirty: &[&SurfaceFrame<'_>] = if let [sf] = frame.surfaces {
            let surf = &self.surfaces[&sf.id];
            let needs_draw = sf.changed || self.wants_redraw(filters, surf);
            if needs_draw {
                if !prepared.contains_key(&sf.id) && self.plane_only_frames(filters, sf) {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                    &[]
                } else {
                    single_dirty = [sf];
                    &single_dirty
                }
            } else {
                many_dirty = Vec::new();
                self.include_ready_planes(frame, &mut many_dirty);
                if let [sf] = many_dirty.as_slice()
                    && !prepared.contains_key(&sf.id)
                    && self.plane_only_frames(filters, sf)
                {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                    many_dirty.clear();
                }
                &many_dirty
            }
        } else {
            many_dirty = frame
                .surfaces
                .iter()
                .filter(|sf| sf.changed || self.wants_redraw(filters, &self.surfaces[&sf.id]))
                .collect();
            self.include_ready_planes(frame, &mut many_dirty);
            // A surface whose only change is new external frames on layers
            // its committed plan promotes presents them through the planes
            // alone — no lowering, no draws, no part blit (#90). Any other
            // change takes the full render path. The admission lives in
            // `self.plane_only`, rebuilt per render, so it can never outlive
            // the frame that made it.
            let mut full = 0;
            for i in 0..many_dirty.len() {
                let sf = many_dirty[i];
                if !prepared.contains_key(&sf.id) && self.plane_only_frames(filters, sf) {
                    self.plane_only.push(sf.id);
                    self.surfaces
                        .get_mut(&sf.id)
                        .expect("dirty surface must exist")
                        .present_pending = true;
                } else {
                    many_dirty[full] = sf;
                    full += 1;
                }
            }
            many_dirty.truncate(full);
            &many_dirty
        };
        if dirty.is_empty() {
            self.drain_timestamps();
            if filters.has_preparing() {
                stats.filters_pending = self.count_pending_filters(filters, frame.surfaces);
            }
            diag::set_phase("present");
            return self.present_windows(frame);
        }
        let timing = self.filter_timing(frame, origin);
        self.frame_pass_count = 0;
        self.frame_submission = None;
        self.pass_meta.clear();
        #[cfg(unix)]
        {
            self.fast_ts = None;
        }
        // Produce, then plan, then lower and encode: a rendered
        // producer's new ring frame must be its current frame before
        // `ready_planes`/`lower_content` build this frame's plane
        // candidates, and one render serves every dirty surface.
        self.render_producers(dirty, frame.time)?;
        // Lower every dirty surface first: the GPU timestamp bracket must
        // start after CPU lowering (rasters, uploads) so it measures GPU
        // work only. Instances, stops and globals are appended frame-wide
        // at per-surface bases so a later surface's upload can't clobber
        // an earlier one before it is encoded.
        // Take the states out so the lowering workers own them.
        let t_lower = Instant::now();
        let wait = stats.phases.wait_seconds;
        let mut inputs = std::mem::take(&mut self.inputs_scratch);
        inputs.clear();
        inputs.extend(dirty.iter().map(|sf| self.projective_inputs(filters, sf)));
        let mut pending = std::mem::take(&mut self.pending_scratch);
        pending.clear();
        pending.extend(dirty.iter().map(|id| {
            self.surfaces
                .remove(&id.id)
                .expect("dirty surface must exist")
        }));
        // Attach the active persistent UMA instance buffer directly to the
        // frame on single-surface steady frames so lowering writes directly
        // into GPU memory with zero per-frame copy — in compact 32-byte glyph
        // layout when the surface was pure solid glyphs, else full `Instance`.
        if pending.len() == 1 && !pending[0].promotes {
            if pending[0].compact_glyph_hint > 0 && self.instances.is_storage() {
                let hint = pending[0].compact_glyph_hint;
                let mut attached = false;
                if let Some(mut direct) = self.direct_uploads.take() {
                    let ready = match direct.acquire(&self.device) {
                        Ok(upload::Acquire::Ready) => true,
                        Ok(upload::Acquire::Wait(submission)) => {
                            let start = Instant::now();
                            let waited = self.wait(&submission, "direct upload");
                            stats.phases.wait_seconds += start.elapsed().as_secs_f64();
                            waited.is_ok() && direct.check_mapped().is_ok()
                        }
                        Err(_) => false,
                    };
                    if ready && let Some((ptr, byte_cap)) = direct.active_instances_raw() {
                        let glyph_size = std::mem::size_of::<instance::CompactGlyph>();
                        let glyph_align = std::mem::align_of::<instance::CompactGlyph>();
                        let cap = usize::try_from(byte_cap).unwrap_or(0) / glyph_size;
                        if cap >= hint && (ptr.as_ptr() as usize).is_multiple_of(glyph_align) {
                            // SAFETY: `direct_uploads` slot is acquired and GPU-idle,
                            // `ptr` is aligned to `CompactGlyph`, covers `cap` slots,
                            // and is detached before `direct_uploads.submitted()`.
                            unsafe {
                                pending[0]
                                    .frame
                                    .compact_glyphs
                                    .attach_direct(ptr.cast::<instance::CompactGlyph>(), cap);
                            }
                            attached = true;
                        }
                    }
                    self.direct_uploads = Some(direct);
                }
                if !attached {
                    pending[0].frame.compact_glyphs.activate_vec(hint);
                }
            } else if pending[0].direct_instance_hint > 0
                && let Some(mut direct) = self.direct_uploads.take()
            {
                let ready = match direct.acquire(&self.device) {
                    Ok(upload::Acquire::Ready) => true,
                    Ok(upload::Acquire::Wait(submission)) => {
                        let start = Instant::now();
                        let waited = self.wait(&submission, "direct upload");
                        stats.phases.wait_seconds += start.elapsed().as_secs_f64();
                        waited.is_ok() && direct.check_mapped().is_ok()
                    }
                    Err(_) => false,
                };
                if ready && let Some((ptr, byte_cap)) = direct.active_instances_raw() {
                    let inst_size = std::mem::size_of::<instance::Instance>();
                    let inst_align = std::mem::align_of::<instance::Instance>();
                    let cap = usize::try_from(byte_cap).unwrap_or(0) / inst_size;
                    if cap >= pending[0].direct_instance_hint
                        && (ptr.as_ptr() as usize).is_multiple_of(inst_align)
                    {
                        // SAFETY: `direct_uploads` slot is acquired and GPU-idle,
                        // `ptr` is aligned to `Instance`, covers `cap` slots, and
                        // is detached before `direct_uploads.submitted()`.
                        unsafe {
                            pending[0]
                                .frame
                                .instances
                                .attach_direct(ptr.cast::<instance::Instance>(), cap);
                        }
                    }
                }
                self.direct_uploads = Some(direct);
            }
        }
        let mut results = std::mem::take(&mut self.results_scratch);
        results.clear();
        diag::set_phase("lower");
        self.lower_all(
            filters,
            &mut pending,
            dirty,
            &mut inputs,
            prepared,
            &mut results,
        );
        // GPU coverage generations count once per commit, wherever the
        // entry landed (water-rs/waterui#3081).
        stats.paths_rasterized += self.gpu_cov.generated();
        #[expect(
            clippy::iter_with_drain,
            reason = "reuses `pending_scratch` heap capacity across frames"
        )]
        for (id, mut surf) in dirty.iter().zip(pending.drain(..)) {
            surf.plane_resources = (self.images_gen, self.image_replacements, surf.interop);
            self.surfaces.insert(id.id, surf);
        }
        self.pending_scratch = pending;
        self.inputs_scratch = inputs;
        let mut inst_base = 0u32;
        let mut stop_base = 0u32;
        let mut globals_base = 0u32;
        let mut result = Ok(());
        #[expect(
            clippy::iter_with_drain,
            reason = "reuses `results_scratch` heap capacity across frames"
        )]
        for (sf, lowered) in dirty.iter().zip(results.drain(..)) {
            let id = sf.id;
            result = self.lower_surface(
                filters,
                id,
                stats,
                inst_base,
                stop_base,
                globals_base,
                lowered,
            );
            if result.is_err() {
                break;
            }
            if let Some(surf) = self.surfaces.get(&id) {
                inst_base += u32::try_from(surf.frame.instance_len()).unwrap_or(u32::MAX);
                stop_base += u32::try_from(surf.frame.stops.len()).unwrap_or(u32::MAX);
                globals_base += u32::try_from(surf.frame.passes.len())
                    .unwrap_or(u32::MAX)
                    .saturating_add(surf.frame.reduce_slots());
            }
        }
        results.clear();
        self.results_scratch = results;
        // On a pure solid-glyph single-pass frame (e.g. Frame 0 before
        // `compact_glyph_hint` is primed), compact `instances` into 32-byte
        // `CompactGlyph` records before upload so `glyph_fast` runs on Frame 0
        // instead of compiling `engine0` once and discarding it on Frame 1.
        if result.is_ok()
            && dirty.len() == 1
            && self.instances.is_storage()
            && let Some(surf) = self.surfaces.get_mut(&dirty[0].id)
            && !surf.frame.compact_glyphs.is_active()
        {
            let len = surf.frame.instances.len();
            if len > 0
                && surf.frame.compact_glyph_candidates == len
                && !surf.promotes
                && surf.format != wgpu::TextureFormat::Rgba32Float
                && surf.frame.passes.len() == 1
                && surf.frame.shadows.is_empty()
                && surf.frame.filters.is_empty()
                && surf.frame.reduces.is_empty()
                && surf.frame.mips.is_empty()
                && surf.frame.external.is_empty()
                && surf.composed.is_empty()
                && surf.realized.is_empty()
                && surf.composition.epochs().next().is_none()
                && surf.frame.passes[0].target == lower::Target::Part(0)
                && surf.frame.passes[0].clear.is_some()
                && surf.frame.passes[0].space == cherenkov::BlendSpace::Linear
                && !coverage_order(&surf.frame.passes[0])
                && surf.frame.passes[0].capture.is_none()
                && surf.frame.passes[0].backdrop_copy.is_none()
                && resolve::of(&surf.frame.passes[0]).is_none()
                && self.config.damage_diag.is_none()
                && surf.direct_read_cooldown == 0
            {
                surf.frame.compact_instances_to_glyphs();
            }
        }
        result = result.and_then(|()| self.upload_frame(dirty, stats));
        for sf in dirty {
            if let Some(surf) = self.surfaces.get_mut(&sf.id) {
                let len = surf.frame.instance_len();
                surf.uploaded_instances = u32::try_from(len).unwrap_or(u32::MAX);
                let has_hoist = surf
                    .frame
                    .passes
                    .iter()
                    .any(|p| coverage_order(p) && !p.hoisted_waves.is_empty());
                let direct_read =
                    surf.frame.instances.is_direct() && surf.frame.instances.was_direct_read();
                if direct_read {
                    surf.direct_read_backoff = if surf.direct_read_backoff == 0 {
                        16
                    } else {
                        surf.direct_read_backoff.saturating_mul(2)
                    };
                    surf.direct_read_cooldown = surf.direct_read_backoff;
                } else {
                    if surf.frame.instances.is_direct() {
                        surf.direct_read_backoff = 0;
                    }
                    surf.direct_read_cooldown = surf.direct_read_cooldown.saturating_sub(1);
                }
                let read_back = has_hoist
                    || surf.frame.passes.len() != 1
                    || !surf.frame.shadows.is_empty()
                    || self.config.damage_diag.is_some()
                    || surf.direct_read_cooldown > 0;
                let overflow_need = surf.frame.instances.direct_overflow_need();
                if read_back {
                    surf.direct_reserve_floor = 0;
                } else if overflow_need > 0 {
                    surf.direct_reserve_floor = surf.direct_reserve_floor.max(overflow_need);
                } else if surf.frame.instances.is_direct() {
                    surf.direct_reserve_floor = 0;
                }
                surf.direct_instance_hint = if read_back {
                    0
                } else {
                    len.max(surf.direct_reserve_floor)
                };
                let compact_eligible = self.instances.is_storage()
                    && !surf.promotes
                    && surf.format != wgpu::TextureFormat::Rgba32Float
                    && surf.frame.passes.len() == 1
                    && surf.frame.shadows.is_empty()
                    && surf.frame.filters.is_empty()
                    && surf.frame.reduces.is_empty()
                    && surf.frame.mips.is_empty()
                    && surf.frame.external.is_empty()
                    && surf.composed.is_empty()
                    && surf.realized.is_empty()
                    && surf.composition.epochs().next().is_none()
                    && surf.frame.passes[0].target == lower::Target::Part(0)
                    && surf.frame.passes[0].clear.is_some()
                    && surf.frame.passes[0].space == cherenkov::BlendSpace::Linear
                    && (surf.frame.compact_glyphs.is_active()
                        || surf.frame.compact_glyph_candidates == len)
                    && !coverage_order(&surf.frame.passes[0])
                    && surf.frame.passes[0].capture.is_none()
                    && surf.frame.passes[0].backdrop_copy.is_none()
                    && resolve::of(&surf.frame.passes[0]).is_none()
                    && len > 0
                    && !read_back;
                surf.compact_glyph_hint = if compact_eligible { len } else { 0 };
                if result.is_err() {
                    surf.frame.instances.detach_direct();
                    surf.frame.compact_glyphs.detach();
                }
            }
        }
        stats.phases.lower_seconds =
            prepared_seconds + t_lower.elapsed().as_secs_f64() - (stats.phases.wait_seconds - wait);
        tracing::debug!(
            surfaces = dirty.len(),
            lower_ms = stats.phases.lower_seconds * 1e3,
            ok = result.is_ok(),
            "frame lowered"
        );
        if result.is_ok() {
            self.update_producer_wakes();
            for sf in dirty {
                self.render_shaders(
                    sf.id,
                    frame
                        .time
                        .instant()
                        .saturating_duration_since(origin)
                        .as_secs_f32(),
                )?;
            }
            diag::set_phase("encode");
            let t = Instant::now();
            let allow_fast = dirty.len() == 1;
            for sf in dirty {
                let count = self.frame_pass_count;
                let meta = self.pass_meta.len();
                if let Err(error) = self.encode_surface(
                    filters,
                    filter_pipelines,
                    sf.id,
                    frame.id,
                    timing,
                    stats,
                    allow_fast,
                ) {
                    if let Some(surf) = self.surfaces.get_mut(&sf.id) {
                        surf.frame.instances.detach_direct();
                        surf.frame.compact_glyphs.detach();
                    }
                    self.frame_pass_count = count;
                    self.pass_meta.truncate(meta);
                    #[cfg(unix)]
                    {
                        self.fast_ts = None;
                    }
                    result = Err(error);
                    break;
                }
                self.finish_projective(sf.id);
                let surface = self.surfaces.get_mut(&sf.id).expect("rendered surface");
                #[cfg(target_os = "android")]
                {
                    surface.present_generation += 1;
                }
                surface.present_pending = surface.window.is_some()
                    || surface.promotes
                    || self.exports.contains_key(&sf.id);
            }
            let mut query_complete: Option<Arc<AtomicU8>> = None;
            #[cfg(unix)]
            if let Some(fast_ts) = self.fast_ts.take() {
                diag::set_phase("timestamps");
                let t = Instant::now();
                let complete = self
                    .ready_flags
                    .pop()
                    .unwrap_or_else(|| Arc::new(AtomicU8::new(0)));
                complete.store(0, Ordering::Relaxed);
                let submission = self.frame_submission.clone().expect("a timed frame drew");
                #[cfg(target_vendor = "apple")]
                if let Some(fast) = &mut self.metal_fast {
                    fast.record_timing(
                        frame.id,
                        submission,
                        fast_ts.slot as usize,
                        fast_ts.width,
                        fast_ts.height,
                        fast_ts.format,
                        Arc::clone(&complete),
                    );
                    query_complete = Some(complete);
                }
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if let Some(fast) = &mut self.vulkan_fast {
                    fast.record_timing(
                        frame.id,
                        submission,
                        fast_ts.slot,
                        fast_ts.width,
                        fast_ts.height,
                        fast_ts.format,
                        Arc::clone(&complete),
                    );
                    query_complete = Some(complete);
                }
                stats.phases.stamp_seconds += t.elapsed().as_secs_f64();
            }
            if query_complete.is_none()
                && self.timestamps
                && self.frame_pass_count > 0
                && self.query_set.is_some()
            {
                diag::set_phase("timestamps");
                let t = Instant::now();
                let complete = self
                    .ready_flags
                    .pop()
                    .unwrap_or_else(|| Arc::new(AtomicU8::new(0)));
                complete.store(0, Ordering::Relaxed);
                let query_set = self.query_set.take().expect("a timed frame owns queries");
                let submission = self.frame_submission.clone();
                self.pending_queries.push_back(PendingQueries {
                    frame: frame.id,
                    submission,
                    query_set,
                    base: self.query_base,
                    capacity: self.query_capacity,
                    count: 2 * self.frame_pass_count,
                    meta: std::mem::take(&mut self.pass_meta),
                    complete: Arc::clone(&complete),
                });
                query_complete = Some(complete);
                stats.phases.stamp_seconds += t.elapsed().as_secs_f64();
            }
            #[cfg(not(target_arch = "wasm32"))]
            let tracked = if let Some(direct) = &mut self.direct_uploads
                && direct.has_written()
                && let Some(submission) = self.frame_submission.clone()
            {
                let tracker = Arc::clone(&self.tracker);
                let q_flag = query_complete.clone();
                direct.submitted(
                    &self.queue,
                    submission,
                    Some(move || {
                        tracker.retire();
                        if let Some(flag) = q_flag {
                            flag.store(1, Ordering::Release);
                        }
                    }),
                )
            } else {
                false
            };
            #[cfg(target_arch = "wasm32")]
            let tracked = false;
            if !tracked && let Some(q_flag) = query_complete {
                self.queue.on_submitted_work_done(move || {
                    q_flag.store(1, Ordering::Release);
                });
            }
            if result.is_ok() {
                self.finish_picture_coverage();
            }
            self.evict_projective(filters, 0, 0);
            // Set once the encode has consumed the filters' redraw
            // requests (`SurfaceWakes::set`).
            self.update_filter_activity(filters);
            #[cfg(not(target_arch = "wasm32"))]
            if filters.has_preparing() {
                stats.filters_pending = stats
                    .filters_pending
                    .max(self.count_pending_filters(filters, frame.surfaces));
            }
            stats.phases.encode_seconds = t.elapsed().as_secs_f64();
            stats.frame = Some(frame.id);
            self.evict_dead_mask_textures();
        }
        result?;
        diag::set_phase("present");
        let mut redraw = self.present_windows(frame)?;
        self.request_redraw(filters, &mut redraw);
        Ok(redraw)
    }

    fn filter_timing(&mut self, frame: &Frame<'_>, origin: Instant) -> filtrate::EffectFrameTiming {
        let timing = filtrate::EffectFrameTiming::new(
            frame.time.instant().saturating_duration_since(origin),
            self.last_frame.map_or(std::time::Duration::ZERO, |last| {
                frame.time.instant().saturating_duration_since(last)
            }),
            frame.id.get(),
        );
        self.last_frame = Some(frame.time.instant());
        timing
    }

    /// Sets each producer's redraw wakes to the surfaces whose frames drew
    /// it: a request wakes the host of each, through the surface's own
    /// waker — the same frame-membership model
    /// [`Self::update_filter_activity`] applies to filters, so a binding
    /// whose layer was detached (and may return) wakes nothing until it is
    /// drawn again.
    fn update_producer_wakes(&mut self) {
        if self.producers.is_empty() {
            return;
        }
        let mut uses: FxHashMap<ProducerId, Vec<cherenkov::CompletionWaker>> = FxHashMap::default();
        for surface in self.surfaces.values() {
            for (id, _) in &surface.frame.content {
                let surfaces = uses.entry(*id).or_default();
                if surfaces.last() != Some(&surface.waker) {
                    surfaces.push(surface.waker.clone());
                }
            }
        }
        for (id, producer) in &mut self.producers {
            producer.set_wakes(uses.get(id).map_or(&[][..], Vec::as_slice));
        }
    }

    fn update_filter_activity(&self, filters: &filter::Registry) {
        if filters.is_empty() {
            return;
        }
        // A retained local image keeps the filters its realization ran
        // active: an animating one must make it stale. Each filter's wakes
        // are the surfaces that run it, so a hidden surface's filters wake
        // no host; the frame that shows it runs them.
        let mut uses: FxHashMap<filter::FilterKey, Vec<cherenkov::CompletionWaker>> =
            FxHashMap::default();
        for surface in self.surfaces.values() {
            for key in surface.frame.filters.iter().map(|(_, id)| *id).chain(
                surface.composed.iter().flat_map(|key| {
                    projective_entry(&surface.projective, *key)
                        .deps
                        .filters
                        .iter()
                        .copied()
                }),
            ) {
                let surfaces = uses.entry(key).or_default();
                // Listed surface by surface: one entry per surface.
                if surfaces.last() != Some(&surface.waker) {
                    surfaces.push(surface.waker.clone());
                }
            }
        }
        filters.set_surfaces(&uses);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cold]
    fn count_pending_filters(
        &self,
        filters: &filter::Registry,
        surfaces: &[cherenkov::SurfaceFrame<'_>],
    ) -> u32 {
        let count = surfaces
            .iter()
            .filter_map(|sf| self.surfaces.get(&sf.id))
            .flat_map(|surface| {
                surface.frame.filters.iter().map(|(_, id)| *id).chain(
                    surface.composed.iter().flat_map(|key| {
                        projective_entry(&surface.projective, *key)
                            .deps
                            .filters
                            .iter()
                            .copied()
                    }),
                )
            })
            .filter(|key| filters.is_preparing(*key))
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn install_compiled_shader(&mut self, compiled: CompiledShader) {
        match compiled {
            CompiledShader::Paint(id, entry) => self.shaders.insert(id, entry),
            CompiledShader::Backdrop(id, entry) => {
                self.backdrop_shaders.insert(id, entry);
            }
            CompiledShader::Content(id, entry) => {
                self.content_shaders.insert(id, entry);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_pending_shaders(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        let mut completed = Vec::new();
        let mut ready_ids = Vec::new();
        for (&id, pending) in &self.pending_shaders {
            match pending.rx.try_recv() {
                Ok(outcome) => {
                    ready_ids.push(id);
                    completed.push((id, outcome));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    ready_ids.push(id);
                    completed.push((
                        id,
                        Err(ResourceError::Shader(
                            "shader compilation task exited unexpectedly".into(),
                        )),
                    ));
                }
            }
        }
        for id in ready_ids {
            self.pending_shaders.remove(&id);
        }
        let mut outcomes = Vec::with_capacity(completed.len());
        for (id, outcome) in completed {
            match outcome {
                Ok(compiled) => {
                    self.install_compiled_shader(compiled);
                    outcomes.push((id, Ok(())));
                }
                Err(error) => outcomes.push((id, Err(error))),
            }
        }
        outcomes
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wait_pending_shaders(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        let pending = std::mem::take(&mut self.pending_shaders);
        let mut outcomes = Vec::with_capacity(pending.len());
        for (id, entry) in pending {
            let outcome = match entry.rx.recv() {
                Ok(Ok(compiled)) => {
                    self.install_compiled_shader(compiled);
                    Ok(())
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(ResourceError::Shader(
                    "shader compilation task exited unexpectedly".into(),
                )),
            };
            outcomes.push((id, outcome));
        }
        outcomes
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_shader_compile<F>(&mut self, resource: ResourceId, build: F)
    where
        F: FnOnce() -> Result<CompiledShader, ResourceError> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let wakes = Arc::new(cherenkov::SurfaceWakes::default());
        let ready = Arc::new(AtomicBool::new(false));
        let wakes_bg = Arc::clone(&wakes);
        let ready_bg = Arc::clone(&ready);
        self.pending_shaders
            .insert(resource, PendingShader { rx, wakes, ready });
        blocking::unblock(move || {
            let outcome = build();
            let _ = tx.send(outcome);
            ready_bg.store(true, Ordering::Release);
            wakes_bg.wake();
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the ShaderPaint backend contract; compilation errors surface via poll_pending_resources"
    )]
    pub fn add_shader(
        &mut self,
        id: cherenkov::ShaderId,
        source: &cherenkov::ShaderSource,
    ) -> Result<(), ResourceError> {
        let device = self.device.clone();
        let cache = self.pipeline_cache.clone();
        let source = source.clone();
        let raw = id.raw();
        self.spawn_shader_compile(ResourceId::Shader(id), move || {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let entry = paint::Entry::new(&device, &source, &cache);
            if let Some(error) = pollster::block_on(scope.pop()) {
                return Err(ResourceError::Shader(error.to_string()));
            }
            cache.persist();
            Ok(CompiledShader::Paint(raw, entry))
        });
        Ok(())
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn add_shader(
        &mut self,
        id: cherenkov::ShaderId,
        source: &cherenkov::ShaderSource,
    ) -> Result<(), ResourceError> {
        self.shaders
            .add(&self.device, id.raw(), source, &self.pipeline_cache)
            .await
    }

    /// Compiles `source` into a backdrop effect pipeline per target
    /// format. The module text is the stock shader with the stub
    /// `backdrop_effect` removed and the user source appended — the
    /// stub sits between two `// backdrop-effect-stub` marker lines, so
    /// removal is a plain string split.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn add_backdrop_shader(
        &mut self,
        id: cherenkov::BackdropShaderId,
        source: &cherenkov::BackdropShaderSource,
    ) -> Result<(), ResourceError> {
        // Validate union WGSL fast on the main thread so invalid WGSL fails
        // synchronously before spawning background compilation.
        let validated_union = backdrop_effect_text(&source.source, true);
        let samples_blur = shaders::reads_backdrop_blur(shaders::validate_wgsl(&validated_union)?);
        let union_source: std::sync::Arc<str> = self
            .shader_delivery
            .backdrop_effect_text(&source.source, true)
            .into();
        let plain_source = self
            .shader_delivery
            .backdrop_effect_text(&source.source, false)
            .into_owned();
        let device = self.device.clone();
        let pipeline_layout = self.pipeline_layout.clone();
        let cache = self.pipeline_cache.clone();
        let scratch_format = self.scratch_format;
        let raw = id.raw();
        self.spawn_shader_compile(ResourceId::BackdropShader(id), move || {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("backdrop effect"),
                source: wgpu::ShaderSource::Wgsl(plain_source.into()),
            });
            let mut pipelines: FormatCells<Option<Result<wgpu::RenderPipeline, ResourceError>>> =
                Default::default();
            for format in [WORKING_FORMAT, scratch_format] {
                let slot = format_slot(format);
                if pipelines[slot].is_none() {
                    pipelines[slot] = Some(
                        compile_pipeline(
                            &device,
                            &pipeline_layout,
                            cache.handle.as_ref(),
                            &shaders::wgsl_painter_program(&module),
                            format,
                            CoveragePass::Painter(false),
                        )
                        .map_err(|e| ResourceError::Shader(e.to_string())),
                    );
                }
            }
            let scope_error = pollster::block_on(scope.pop());
            if let Some(error) = scope_error {
                return Err(ResourceError::Shader(format!("{error}")));
            }
            let mut plain = <[FormatCells<Option<wgpu::RenderPipeline>>; 2]>::default();
            for (cell, built) in plain[0].iter_mut().zip(pipelines) {
                *cell = built.transpose()?;
            }
            cache.persist();
            Ok(CompiledShader::Backdrop(
                raw,
                BackdropShaderEntry {
                    plain_module: module,
                    union_source,
                    samples_blur,
                    union_module: None,
                    plain,
                    union: Default::default(),
                },
            ))
        });
        Ok(())
    }

    /// The wasm variant of [`GpuRenderer::add_backdrop_shader`].
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn add_backdrop_shader(
        &mut self,
        id: cherenkov::BackdropShaderId,
        source: &cherenkov::BackdropShaderSource,
    ) -> Result<(), ResourceError> {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        // The union-shaped text validates now — invalid WGSL still
        // fails fast — but its module builds on the first union use in
        // `prepare_lazy_pipelines`.
        let validated_union = backdrop_effect_text(&source.source, true);
        let samples_blur = shaders::reads_backdrop_blur(shaders::validate_wgsl(&validated_union)?);
        let union_source: std::sync::Arc<str> = self
            .shader_delivery
            .backdrop_effect_text(&source.source, true)
            .into();
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("backdrop effect"),
                source: wgpu::ShaderSource::Wgsl(
                    self.shader_delivery
                        .backdrop_effect_text(&source.source, false),
                ),
            });
        // One pipeline per distinct working or scratch format on the plain
        // variant — equal formats share one slot (#170).
        let mut pipelines: FormatCells<Option<Result<wgpu::RenderPipeline, ResourceError>>> =
            Default::default();
        for format in [WORKING_FORMAT, self.scratch_format] {
            let slot = format_slot(format);
            if pipelines[slot].is_none() {
                pipelines[slot] = Some(
                    create_pipeline(
                        &self.device,
                        &self.config,
                        &self.pipeline_layout,
                        self.pipeline_cache.handle.as_ref(),
                        &shaders::wgsl_painter_program(&module),
                        format,
                        CoveragePass::Painter(false),
                    )
                    .await
                    .map_err(|e| ResourceError::Shader(e.to_string())),
                );
            }
        }
        // The scope is popped before `?` propagates: an early return must
        // not leak an unbalanced error scope. An invalid module reports
        // through the scope and fails the pipelines only as a
        // consequence: surface it first.
        let scope_error = scope.pop().await;
        if let Some(error) = scope_error {
            return Err(ResourceError::Shader(format!("{error}")));
        }
        let mut plain = <[FormatCells<Option<wgpu::RenderPipeline>>; 2]>::default();
        for (cell, built) in plain[0].iter_mut().zip(pipelines) {
            *cell = built.transpose()?;
        }
        self.backdrop_shaders.insert(
            id.raw(),
            BackdropShaderEntry {
                plain_module: module,
                union_source,
                samples_blur,
                union_module: None,
                plain,
                union: Default::default(),
            },
        );
        Ok(())
    }

    /// Frees a backdrop effect shader's pipelines. A member that still
    /// samples it fails at encode with a render error.
    pub fn remove_backdrop_shader(&mut self, id: cherenkov::BackdropShaderId) {
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_shaders.remove(&ResourceId::BackdropShader(id));
        self.backdrop_shaders.remove(&id.raw());
    }

    /// Compiles `source` into a content effect pipeline per target format
    /// on the background blocking pool so UI/main-thread callers never stall.
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the ContentShaders backend contract; compilation errors surface via poll_pending_resources"
    )]
    pub fn add_content_shader(
        &mut self,
        id: cherenkov::ContentShaderId,
        source: &cherenkov::ContentShaderSource,
    ) -> Result<(), ResourceError> {
        let text = self
            .shader_delivery
            .content_effect_text(&source.source)
            .into_owned();
        let device = self.device.clone();
        let pipeline_layout = self.pipeline_layout.clone();
        let cache = self.pipeline_cache.clone();
        let scratch_format = self.scratch_format;
        let raw = id.raw();
        self.spawn_shader_compile(ResourceId::ContentShader(id), move || {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("content effect"),
                source: wgpu::ShaderSource::Wgsl(text.into()),
            });
            let mut built_cells: FormatCells<Option<Result<wgpu::RenderPipeline, ResourceError>>> =
                Default::default();
            for format in [WORKING_FORMAT, scratch_format] {
                let slot = format_slot(format);
                if built_cells[slot].is_none() {
                    built_cells[slot] = Some(
                        compile_pipeline(
                            &device,
                            &pipeline_layout,
                            cache.handle.as_ref(),
                            &shaders::wgsl_painter_program(&module),
                            format,
                            CoveragePass::Painter(false),
                        )
                        .map_err(|e| ResourceError::Shader(e.to_string())),
                    );
                }
            }
            let scope_error = pollster::block_on(scope.pop());
            if let Some(error) = scope_error {
                return Err(ResourceError::Shader(format!("{error}")));
            }
            let mut pipelines = <[FormatCells<Option<wgpu::RenderPipeline>>; 2]>::default();
            for (cell, built) in pipelines[0].iter_mut().zip(built_cells) {
                *cell = built.transpose()?;
            }
            cache.persist();
            Ok(CompiledShader::Content(
                raw,
                ContentShaderEntry { module, pipelines },
            ))
        });
        Ok(())
    }

    /// The wasm variant of [`GpuRenderer::add_content_shader`].
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn add_content_shader(
        &mut self,
        id: cherenkov::ContentShaderId,
        source: &cherenkov::ContentShaderSource,
    ) -> Result<(), ResourceError> {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("content effect"),
                source: wgpu::ShaderSource::Wgsl(
                    self.shader_delivery.content_effect_text(&source.source),
                ),
            });
        let mut built_cells: FormatCells<Option<Result<wgpu::RenderPipeline, ResourceError>>> =
            Default::default();
        for format in [WORKING_FORMAT, self.scratch_format] {
            let slot = format_slot(format);
            if built_cells[slot].is_none() {
                built_cells[slot] = Some(
                    create_pipeline(
                        &self.device,
                        &self.config,
                        &self.pipeline_layout,
                        self.pipeline_cache.handle.as_ref(),
                        &shaders::wgsl_painter_program(&module),
                        format,
                        CoveragePass::Painter(false),
                    )
                    .await
                    .map_err(|e| ResourceError::Shader(e.to_string())),
                );
            }
        }
        let scope_error = scope.pop().await;
        if let Some(error) = scope_error {
            return Err(ResourceError::Shader(format!("{error}")));
        }
        let mut pipelines = <[FormatCells<Option<wgpu::RenderPipeline>>; 2]>::default();
        for (cell, built) in pipelines[0].iter_mut().zip(built_cells) {
            *cell = built.transpose()?;
        }
        self.content_shaders
            .insert(id.raw(), ContentShaderEntry { module, pipelines });
        Ok(())
    }

    /// Frees a content effect shader's pipelines.
    pub fn remove_content_shader(&mut self, id: cherenkov::ContentShaderId) {
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_shaders.remove(&ResourceId::ContentShader(id));
        self.content_shaders.remove(&id.raw());
    }

    pub fn remove_shader(&mut self, id: cherenkov::ShaderId) {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        #[cfg(not(target_arch = "wasm32"))]
        self.pending_shaders.remove(&ResourceId::Shader(id));
        self.shaders.remove(id.raw());
        for surface in self.surfaces.values_mut() {
            surface
                .shader_textures
                .retain(|key, _| key.shader != id.raw());
            surface.binds1.clear();
            // A retained local image never names a released shader. The
            // release runs once no installed content draws the shader, so
            // an image that sampled it is one no frame composes again.
            retire_projective(surface, &self.device, "shader released", |_, entry| {
                entry.deps.images.iter().any(|image| {
                    matches!(image, lower::ImageSource::Shader(key) if key.shader == id.raw())
                })
            });
        }
    }
    fn render_shaders(&mut self, id: SurfaceId, elapsed: f32) -> Result<(), RenderError> {
        if !self.shaders.has_registrations() {
            return Ok(());
        }
        let surface = self.surfaces.get_mut(&id).expect("registered surface");
        if self.shaders.has_registrations() {
            let keys: FxHashSet<_> = surface
                .frame
                .passes
                .iter()
                .flat_map(|pass| &pass.ranges)
                .filter_map(|range| match &range.image {
                    Some(lower::ImageSource::Shader(key)) => Some(std::sync::Arc::clone(key)),
                    _ => None,
                })
                .collect();
            let count = surface.shader_textures.len();
            surface.shader_textures.retain(|key, _| keys.contains(key));
            if count != surface.shader_textures.len() {
                surface.binds1.clear();
            }
            for key in keys {
                self.shaders.render(
                    &self.device,
                    &self.queue,
                    &key,
                    &mut surface.shader_textures,
                    elapsed,
                )?;
            }
        }
        Ok(())
    }

    /// Renders every producer a drawn binding asked for this frame,
    /// before planning reads its current frame: the wanted set is each
    /// surface's bindings on the layers the frame's tree draws — a
    /// producer whose bound layers are all outside the tree renders
    /// nothing — folded into one output attachment at the componentwise
    /// largest requested size and scale, rendered at most once per
    /// engine frame.
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated display scale fits f32"
    )]
    fn render_producers(
        &mut self,
        dirty: &[&SurfaceFrame<'_>],
        time: FrameTime,
    ) -> Result<(), RenderError> {
        if self.producers.is_empty() {
            return Ok(());
        }
        let mut wanted: FxHashMap<ProducerId, ((u32, u32), f32)> = FxHashMap::default();
        for sf in dirty {
            let surface = self.surfaces.get(&sf.id).expect("registered surface");
            if surface.bindings.is_empty() {
                continue;
            }
            for (layer, _) in sf.tree.layers() {
                let Some(binding) = surface.bindings.get(&layer) else {
                    continue;
                };
                let (wanted_size, wanted_scale) = wanted
                    .entry(binding.producer())
                    .or_insert((binding.size, sf.display.scale as f32));
                wanted_size.0 = wanted_size.0.max(binding.size.0);
                wanted_size.1 = wanted_size.1.max(binding.size.1);
                *wanted_scale = wanted_scale.max(sf.display.scale as f32);
            }
        }
        let mut changed_buffers = Vec::new();
        for (id, (size, scale)) in wanted {
            let producer = self.producers.get_mut(&id).expect("composed GPU producer");
            let prev_buffer = producer.buffer_id();
            producer.render(
                &self.instance,
                &self.adapter,
                &self.device,
                &self.queue,
                time,
                (size, scale),
            )?;
            if producer.buffer_id() != prev_buffer {
                changed_buffers.push(id);
            }
        }
        for id in changed_buffers {
            for surface in self.surfaces.values_mut() {
                retire_binds1(
                    surface,
                    &self.device,
                    self.images_gen,
                    self.atlas.mask_texture_generation(),
                    "producer ring swap",
                    |key| key.0 == Some(Source::Producer(id)),
                );
            }
        }
        for sf in dirty {
            let surface = self.surfaces.get_mut(&sf.id).expect("registered surface");
            for binding in surface.bindings.values_mut() {
                binding.direct = self.producers.get(&binding.producer()).is_some_and(|p| {
                    p.is_rendered()
                        && p.current()
                            .is_some_and(|s| s.rgb_view().is_some() && s.size == binding.size)
                });
            }
        }
        Ok(())
    }

    /// [`render_producers`](Self::render_producers), on the browser
    /// executor.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated display scale fits f32"
    )]
    async fn render_producers(
        &mut self,
        dirty: &[&SurfaceFrame<'_>],
        time: FrameTime,
    ) -> Result<(), RenderError> {
        let mut wanted: FxHashMap<ProducerId, ((u32, u32), f32)> = FxHashMap::default();
        for sf in dirty {
            let surface = self.surfaces.get(&sf.id).expect("registered surface");
            if surface.bindings.is_empty() {
                continue;
            }
            for (layer, _) in sf.tree.layers() {
                let Some(binding) = surface.bindings.get(&layer) else {
                    continue;
                };
                let (wanted_size, wanted_scale) = wanted
                    .entry(binding.producer())
                    .or_insert((binding.size, sf.display.scale as f32));
                wanted_size.0 = wanted_size.0.max(binding.size.0);
                wanted_size.1 = wanted_size.1.max(binding.size.1);
                *wanted_scale = wanted_scale.max(sf.display.scale as f32);
            }
        }
        let mut changed_buffers = Vec::new();
        for (id, (size, scale)) in wanted {
            let producer = self.producers.get_mut(&id).expect("composed GPU producer");
            let prev_buffer = producer.buffer_id();
            producer
                .render(
                    &self.instance,
                    &self.adapter,
                    &self.device,
                    &self.queue,
                    time,
                    (size, scale),
                )
                .await?;
            if producer.buffer_id() != prev_buffer {
                changed_buffers.push(id);
            }
        }
        for id in changed_buffers {
            for surface in self.surfaces.values_mut() {
                retire_binds1(
                    surface,
                    &self.device,
                    self.images_gen,
                    self.atlas.mask_texture_generation(),
                    "producer ring swap",
                    |key| key.0 == Some(Source::Producer(id)),
                );
            }
        }
        for sf in dirty {
            let surface = self.surfaces.get_mut(&sf.id).expect("registered surface");
            for binding in surface.bindings.values_mut() {
                binding.direct = self.producers.get(&binding.producer()).is_some_and(|p| {
                    p.is_rendered()
                        && p.current()
                            .is_some_and(|s| s.rgb_view().is_some() && s.size == binding.size)
                });
            }
        }
        Ok(())
    }

    /// Every visible surface that wants the next frame asks for it on
    /// its own entry: a filter, animated shader or producer source
    /// names exactly the surface it draws into — one animating surface
    /// never marks every other surface's deadline.
    fn request_redraw(&self, filters: &filter::Registry, redraw: &mut FrameRedraw) {
        for (id, surface) in &self.surfaces {
            if surface.visibility != Visibility::Visible {
                continue;
            }
            if surface
                .frame
                .filters
                .iter()
                .any(|(_, id)| filters.wants_redraw(*id))
                || surface
                    .shader_textures
                    .keys()
                    .any(|key| self.shaders.is_time_dependent(key))
            {
                redraw.request(*id, surface.refresh);
            }
            if let Some(rate) = surface.content_redraw_rate(&self.producers) {
                redraw.request(*id, rate);
            }
            if let Some(rate) = surface.content_source_rate(&self.producers) {
                redraw.vote(*id, rate);
            }
        }
    }

    /// Opens a window target. Apple windows expose the view's layer: the
    /// engine builds its planes under it and presents its parts there, so
    /// no single swapchain exists. A plane's main-queue attach wakes the
    /// host through the surface's `waker` when it lands, pulling the frame
    /// that promotes the born candidate.
    #[cfg(target_vendor = "apple")]
    fn open_window(
        &mut self,
        id: SurfaceId,
        window: crate::WindowTarget,
        size: (u32, u32),
        waker: cherenkov::CompletionWaker,
    ) -> Result<Option<present::WindowSurface>, SurfaceError> {
        let system = planes::apple::LayerPlanes::new(
            &self.instance,
            &self.adapter,
            &self.device,
            &self.queue,
            window.parent?,
            size,
            window.output,
            window.probe,
            waker,
        );
        self.planes.insert(id, system);
        self.presenter.get_or_insert_with(|| {
            present::Presenter::with_cache(
                &self.device,
                self.shader_delivery,
                self.pipeline_cache.clone(),
            )
        });
        Ok(None)
    }

    /// Opens a window target: one swapchain the surface's target is blitted
    /// onto.
    #[cfg(not(target_vendor = "apple"))]
    fn open_window(
        &mut self,
        _id: SurfaceId,
        window: crate::WindowTarget,
        size: (u32, u32),
    ) -> Result<Option<present::WindowSurface>, SurfaceError> {
        let surface = present::WindowSurface::new(
            &self.instance,
            &self.adapter,
            &self.device,
            window.handle,
            size,
            window.output,
            window.probe,
        )?;
        self.presenter.get_or_insert_with(|| {
            present::Presenter::with_cache(
                &self.device,
                self.shader_delivery,
                self.pipeline_cache.clone(),
            )
        });
        Ok(Some(surface))
    }

    /// Registers a rendered producer's content; the first drawn binding
    /// runs its `setup` (`cherenkov::GpuContent`). A handle created and
    /// dropped while this add was still queued already retired the
    /// producer: its retirement can beat the add on the producer's own
    /// queue, so a `pending_retire` id lands already retired.
    pub fn add_gpu_producer(&mut self, id: ProducerId, content: crate::interop::GpuContentBox) {
        if self.pending_retire.remove(&id) {
            return;
        }
        self.producers
            .insert(id, gpu_content::Producer::rendered(content));
    }

    /// Registers a submitted-frame producer (`cherenkov::GpuContent`). A
    /// frame producer has no setup: the first [`Self::submit_frame`]
    /// supplies its frame, and the render loop wakes the surfaces the
    /// frame lands on.
    pub fn add_frame_producer(&mut self, id: ProducerId) {
        if self.pending_retire.remove(&id) {
            return;
        }
        self.producers
            .insert(id, gpu_content::Producer::submitted());
    }

    /// Retires a producer: its last handle dropped, so no binding of it
    /// remains — only its device resources are still registered. A
    /// retirement that beat its producer's registration to this thread
    /// is remembered: the add lands already retired.
    pub fn retire_gpu_producer(&mut self, id: ProducerId) {
        if self.producers.remove(&id).is_none() {
            self.pending_retire.insert(id);
        }
        for surface in self.surfaces.values_mut() {
            retire_binds1(
                surface,
                &self.device,
                self.images_gen,
                self.atlas.mask_texture_generation(),
                "producer retired",
                |key| key.0 == Some(Source::Producer(id)),
            );
        }
    }

    /// Sets or clears a producer's latched non-redrawing source cadence vote.
    pub fn set_producer_source_rate(&mut self, id: ProducerId, rate: Option<FrameRate>) {
        if let Some(producer) = self.producers.get_mut(&id) {
            producer.set_source_rate(rate);
        }
    }

    /// Binds a layer on `surface` to `producer` at the size the layer
    /// needs (`cherenkov::GpuContent`). A layer has one content kind at a
    /// time; a size change is a new binding. Returns the current frame's
    /// declared alpha for the layer's alpha contract — `None` before the
    /// producer's first frame.
    pub fn bind_gpu_producer(
        &mut self,
        surface: SurfaceId,
        layer: LayerId,
        producer: &cherenkov::GpuProducer<crate::Gpu>,
        size: (u32, u32),
    ) -> Option<bool> {
        let _diag_guard = diag::Guard::scope(self.diag.as_ref());
        let state = self.surfaces.get_mut(&surface).expect("GPU surface exists");
        state.layers.remove(&layer);
        state.hosted.remove(&layer);
        Self::unbind_producer(
            state,
            &self.device,
            self.images_gen,
            self.atlas.mask_texture_generation(),
            layer,
        );
        let producer_id = producer.id();
        state
            .bindings
            .insert(layer, gpu_content::Binding::new(producer.clone(), size));
        state.interop += 1;
        #[cfg(target_os = "android")]
        let promotes = state.promotes;
        let producer = self.producers.get(&producer_id);
        assert!(producer.is_some(), "GPU producer registered");
        let slot = producer.and_then(gpu_content::Producer::current);
        #[cfg(target_os = "android")]
        if promotes && let Some(slot) = slot {
            Self::trace_android_frame_eligibility(layer, producer_id, &slot.frame);
        }
        slot.map(|slot| slot.frame.alpha() == crate::interop::RgbAlpha::Opaque)
    }

    #[cfg(target_os = "android")]
    fn trace_android_frame_eligibility(
        layer: LayerId,
        producer: ProducerId,
        frame: &crate::interop::ExternalFrame,
    ) {
        if !<planes::Platform as planes::Compositor>::shows(frame) {
            let reason = match &frame.planes {
                crate::interop::FramePlanes::Native(native) => {
                    surface_control::planes::ineligible(native)
                        .unwrap_or(surface_control::planes::Ineligible::NotABuffer)
                }
                _ => surface_control::planes::Ineligible::NotABuffer,
            };
            tracing::debug!(
                target: "cherenkov::planes",
                layer = ?layer,
                producer = ?producer,
                reason = ?Some(reason),
                "external frame eligibility"
            );
        }
    }

    /// Binds a layer on `surface` to a hosted system layer at `extent` in
    /// its content coordinates (`cherenkov::HostedLayers`). A layer has one
    /// content kind at a time. The object shows in one place: a binding of
    /// it on another layer — of this surface or another — is released, and
    /// that surface lowers again so its planes let it go.
    #[cfg(any(target_vendor = "apple", target_os = "android", target_arch = "wasm32"))]
    pub fn bind_hosted(
        &mut self,
        surface: SurfaceId,
        layer: LayerId,
        object: planes::Hosted,
        extent: kurbo::Size,
    ) {
        for (&id, state) in &mut self.surfaces {
            let before = state.hosted.len();
            state
                .hosted
                .retain(|&at, bound| (id, at) == (surface, layer) || !bound.object.is(&object));
            if state.hosted.len() != before {
                state.plan_dirty = true;
            }
        }
        let state = self.surfaces.get_mut(&surface).expect("GPU surface exists");
        state.layers.remove(&layer);
        Self::unbind_producer(
            state,
            &self.device,
            self.images_gen,
            self.atlas.mask_texture_generation(),
            layer,
        );
        state
            .hosted
            .insert(layer, planes::HostedBinding { object, extent });
        state.interop += 1;
    }

    /// Releases `layer`'s binding, if any: the bind groups sampling the
    /// producer's current frame retire. A drop that held the producer's
    /// last reference posts its retirement onto the producer's own
    /// queue — it never blocks this thread on the channel it drains.
    fn unbind_producer(
        state: &mut SurfaceState,
        device: &wgpu::Device,
        images_gen: u64,
        mask_gen: u64,
        layer: LayerId,
    ) {
        let Some(binding) = state.bindings.remove(&layer) else {
            return;
        };
        let id = binding.producer();
        state.interop += 1;
        // #169 A4: only bind groups referencing this producer's
        // attachment went stale — drop them, keep the rest.
        retire_binds1(
            state,
            device,
            images_gen,
            mask_gen,
            "producer unbound",
            |key| key.2 == Some(lower::ImageSource::Content(id)),
        );
    }

    /// Detaches every live producer and drops its device resources —
    /// the device-replacement contract: a rendered producer's content
    /// comes back for the next renderer to register again (its first
    /// drawn binding runs `setup` on the new device); a frame
    /// producer's frame dropped with the device — its sink's next
    /// submit supplies one.
    pub fn drain_gpu_producers(
        &mut self,
    ) -> Vec<(ProducerId, cherenkov::DrainedProducer<crate::Gpu>)> {
        for surface in self.surfaces.values_mut() {
            if !surface.bindings.is_empty() {
                surface.interop += 1;
                surface.bindings.clear();
            }
        }
        self.producers
            .drain()
            .map(|(id, producer)| {
                (
                    id,
                    producer.into_content().map_or_else(
                        || cherenkov::DrainedProducer::Frame,
                        cherenkov::DrainedProducer::Rendered,
                    ),
                )
            })
            .collect()
    }

    /// Installs a submitted frame as `producer`'s current frame
    /// (`cherenkov::GpuContent`): every binding of the producer shows it,
    /// sampled where the frame lands — never copied or rasterized — and
    /// the layers bound on any surface come back for the surface's plane
    /// bookkeeping.
    pub fn submit_frame(
        &mut self,
        id: ProducerId,
        frame: crate::interop::ExternalFrame,
    ) -> Vec<(SurfaceId, LayerId)> {
        // Registration prepares the external-frame family — the layout
        // and pipelines, and for a native frame the Vulkan context — so
        // a cold frame's encode does not pay their creation (#170, #165).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let needs_native = matches!(&frame.planes, crate::interop::FramePlanes::Native(_));
        let mut bound = Vec::new();
        for (sid, state) in &mut self.surfaces {
            let mut draws = false;
            #[cfg(target_os = "android")]
            let start = bound.len();
            for (layer, binding) in &state.bindings {
                if binding.producer() == id {
                    bound.push((*sid, *layer));
                    draws = true;
                }
            }
            if draws {
                // A new frame on a bound layer is the layer's own frame
                // swap: retained binds of the producer's slot re-lower,
                // and the layer's plane hands the system a new buffer.
                state.interop += 1;
                #[cfg(target_os = "android")]
                if state.promotes {
                    for &(_, layer) in &bound[start..] {
                        Self::trace_android_frame_eligibility(layer, id, &frame);
                    }
                }
            }
        }
        if let Some(producer) = self.producers.get_mut(&id) {
            producer.submit(&self.device, &self.queue, frame);
        }
        if let Err(error) = self.ensure_external(&[WORKING_FORMAT, self.scratch_format]) {
            tracing::warn!(%error, "external-frame preparation failed at submission");
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if needs_native {
            self.ensure_native();
        }
        bound
    }

    /// Builds the Vulkan native external-frame context on first need — a
    /// `FramePlanes::Native` registration or a surface-control target
    /// (#170). A failure is recorded once; [`Self::native_missing`]
    /// reports it from then on.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn ensure_native(&mut self) {
        if self.native.is_some() || self.native_error.is_some() {
            return;
        }
        let shared = crate::interop::SharedDevice {
            instance: self.instance.clone(),
            adapter: self.adapter.clone(),
            device: self.device.clone(),
            queue: self.queue.clone(),
        };
        match external::vulkan::shared_for(&shared).and_then(external::vulkan::Native::new) {
            Ok(native) => self.native = Some(native),
            Err(error) => {
                tracing::warn!(%error, "vulkan external-frame context unavailable");
                self.native_error = Some(error.to_string());
            }
        }
    }

    /// Builds the external-frame group-1 layout on first need, and the
    /// external pipeline of every format in `formats` that has none yet.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::unnecessary_wraps,
            reason = "browser WebGPU reports pipeline errors asynchronously, so only the native error scope can fail here"
        )
    )]
    fn ensure_external(&mut self, formats: &[wgpu::TextureFormat]) -> Result<(), RenderError> {
        if self.ext_layout.is_some()
            && formats
                .iter()
                .all(|&format| self.external_pipes[format_slot(format)].is_some())
        {
            return Ok(());
        }
        let ext_layout = self.ext_layout.get_or_insert_with(|| {
            self.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("cherenkov external 1"),
                    entries: &layout_entries(bindings::EXTERNAL_GROUP1),
                })
        });
        let module = self.shader_delivery.external_program(&self.device);
        // Error scopes resolve asynchronously; only the native path pops
        // synchronously. A failure here is an engine bug, so the wasm path
        // reports through the uncaptured-error handler instead.
        #[cfg(not(target_arch = "wasm32"))]
        let error_scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        // One pipeline per distinct format — equal formats share a slot
        // (#170).
        for &format in formats {
            let slot = format_slot(format);
            if self.external_pipes[slot].is_none() {
                self.external_pipes[slot] = Some(create_external_pipeline(
                    &self.device,
                    &self.layout0,
                    ext_layout,
                    &module,
                    format,
                    &self.pipeline_cache,
                ));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(error) = pollster::block_on(error_scope.pop()) {
            return Err(RenderError::Render(format!("external pipeline: {error}")));
        }
        Ok(())
    }

    /// The error a native-frame draw reports when the Vulkan context is
    /// absent — carrying the registration-time failure when one was
    /// recorded (#166, #170).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    fn native_missing(&self) -> RenderError {
        RenderError::Render(self.native_error.as_deref().map_or_else(
            || {
                "a native external frame is installed but the Vulkan context is unavailable"
                    .to_string()
            },
            |error| format!("vulkan external-frame context unavailable: {error}"),
        ))
    }

    /// Builds the projective mip pipeline on the first frame that
    /// composes a projective layer, and the composite pipelines of every
    /// format in `formats` that has none yet.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::unnecessary_wraps,
            reason = "browser WebGPU reports pipeline errors asynchronously, so only the native error scope can fail here"
        )
    )]
    fn ensure_projective(&mut self, formats: &[wgpu::TextureFormat]) -> Result<(), RenderError> {
        if self
            .projective
            .as_ref()
            .is_some_and(|pipelines| formats.iter().all(|&format| pipelines.has(format)))
        {
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        let error_scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipelines = self.projective.get_or_insert_with(|| {
            projective::Pipelines::new(
                &self.device,
                self.shader_delivery,
                &self.layout0,
                self.pipeline_cache.clone(),
            )
        });
        for &format in formats {
            pipelines.prepare(&self.device, format);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(error) = pollster::block_on(error_scope.pop()) {
            self.projective = None;
            return Err(RenderError::Render(format!("projective pipeline: {error}")));
        }
        Ok(())
    }

    fn gpu_memory(&self, filters: &filter::Registry) -> MemoryUsage {
        #[cfg(not(target_arch = "wasm32"))]
        let table_bytes = self.direct_uploads.as_ref().map_or_else(
            || {
                self.instances.size()
                    + self.stops.size()
                    + self.globals.size()
                    + self.uploads.gpu_bytes()
            },
            upload::DirectUploads::gpu_bytes,
        );
        #[cfg(target_arch = "wasm32")]
        let table_bytes = self.instances.size()
            + self.stops.size()
            + self.globals.size()
            + self.uploads.gpu_bytes();
        let gpu = table_bytes
            // The GPU coverage route's arena, draws and scratch buffers.
            + self.gpu_cov.bytes()
            + self
                .planes
                .values()
                .map(planes::SystemPlanes::native_bytes)
                .sum::<u64>()
            + self.image_decode.size()
            + self.atlas.gpu_bytes()
            + self.atlas.mask_texture_bytes()
            + self
                .surfaces
                .values()
                .map(|surf| surf.gpu_bytes())
                .sum::<u64>()
            + self
                .producers
                .values()
                .map(gpu_content::Producer::gpu_bytes)
                .sum::<u64>()
            + self.images.values().map(GpuImage::bytes).sum::<u64>()
            + self
                .bitmaps
                .values()
                .map(|bitmap| bitmap.image.bytes())
                .sum::<u64>();
        let captures = self
            .surfaces
            .values()
            .map(|surf| surf.backdrop_bytes())
            .sum();
        let filter_targets = filters.target_bytes();
        let filter_images = filters.image_bytes();
        let capture_format = self
            .surfaces
            .values()
            .flat_map(|surf| surf.backdrop_groups.values())
            .flat_map(|g| &g.captures)
            .map(|c| format_name(c.target.texture.format()))
            .next();
        // The tile executor's attachments, reported apart from the rest
        // because they are the one allocation the engine makes that it
        // expects device memory *not* to back (#2191). Apple's are
        // memoryless and have no commitment to read; Vulkan's are
        // lazily allocated, and the driver says how much of them it had
        // to commit. Only the committed part is real device memory, so
        // only it joins `gpu`.
        #[cfg(target_vendor = "apple")]
        let (tile_reserved, tile_committed) = (
            self.surfaces
                .values()
                .map(|surf| surf.tile_targets.reserved_bytes())
                .sum(),
            None,
        );
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let (tile_reserved, tile_committed) = self.tile_mirror.ready().map_or((0, None), |m| {
            (m.reserved_bytes(), Some(m.committed_total_bytes()))
        });
        #[cfg(not(unix))]
        let (tile_reserved, tile_committed) = (0, None);
        MemoryUsage {
            gpu: cherenkov::Bytes(
                gpu + filter_targets
                    + filter_images
                    + self.shadow_blur.as_ref().map_or(0, shadow::Blur::gpu_bytes)
                    + tile_committed.unwrap_or(0),
            ),
            cpu: cherenkov::Bytes(0),
            glyph_cache: cherenkov::Bytes(0),
            tile_reserved: cherenkov::Bytes(tile_reserved),
            tile_committed: tile_committed.map(cherenkov::Bytes),
            backdrop_captures: cherenkov::Bytes(captures),
            backdrop_capture_format: capture_format,
            filter_targets: cherenkov::Bytes(filter_targets),
            filter_images: cherenkov::Bytes(filter_images),
        }
    }

    /// Bytes of every retained local image.
    fn projective_bytes(&self) -> u64 {
        self.surfaces
            .values()
            .map(|surf| surf.projective_bytes())
            .sum()
    }

    /// Bytes of the retained picture images the latest frames of the
    /// registered surfaces composed, which [`Self::evict_projective`] never
    /// evicts. Surfaces being lowered are out of the map.
    fn composed_picture_bytes(&self) -> u64 {
        self.surfaces
            .values()
            .flat_map(|surf| {
                surf.projective.iter().flat_map(move |(layer, entries)| {
                    entries.iter().filter(move |entry| {
                        entry.picture.is_some() && surf.composed.contains(&entry.local_key(*layer))
                    })
                })
            })
            .map(projective::Entry::bytes)
            .sum()
    }

    /// Every resident GPU byte except the local images, which are
    /// evictable and give way to everything else.
    fn resident_bytes(&self, filters: &filter::Registry) -> u64 {
        self.gpu_memory(filters).gpu.0 - self.projective_bytes()
    }

    /// The bytes local images may hold: the GPU budget less every other
    /// resident resource.
    fn projective_available(&self, filters: &filter::Registry) -> u64 {
        self.config
            .budget
            .gpu
            .0
            .saturating_sub(self.resident_bytes(filters))
    }

    /// What surface `sf`'s lowering needs to plan and reuse local images.
    /// First drops every retained image no frame can compose again: its
    /// layer is gone or affine, its content stamp moved on, or an image
    /// was replaced since. A resource released under #199's deferred
    /// release is drawn by no installed content, so every image that read
    /// it is among these: none outlives the frame of its release.
    fn projective_inputs(
        &mut self,
        filters: &filter::Registry,
        sf: &SurfaceFrame<'_>,
    ) -> projective::Inputs {
        let replacements = self.image_replacements;
        let tree = sf.tree;
        retire_projective(
            self.surfaces.get_mut(&sf.id).expect("registered surface"),
            &self.device,
            "projective content changed",
            |layer, entry| {
                if entry.picture.is_some() {
                    return !entry.key.is_some_and(|key| key.is_current(0, replacements));
                }
                tree.projective_pose(layer).is_none()
                    || !entry
                        .key
                        .is_some_and(|key| key.is_current(tree.content_stamp(layer), replacements))
            },
        );
        let surf = &self.surfaces[&sf.id];
        projective::Inputs {
            limits: cherenkov::lowering::projective::Limits {
                max_dimension: self.max_texture,
                max_bytes: self.projective_available(filters),
            },
            replacements,
            interop: surf.interop,
            stale: surf.stale_projective(filters, &self.shaders, &self.producers),
            picture_bytes: self
                .projective_available(filters)
                .saturating_sub(self.gpu_cov.generation_reservation())
                .min(self.config.budget.gpu.0 / PICTURE_BUDGET_SHARE),
        }
    }

    /// Admits and allocates surface `id`'s local images for this frame:
    /// every image it composes must fit the budget together, and every
    /// image it realizes gets a texture of its size, reusing the bucket's
    /// texture when the size is unchanged.
    fn allocate_projective(
        &mut self,
        filters: &filter::Registry,
        id: SurfaceId,
        realize: Vec<projective::Realize>,
        composed: Vec<projective::LocalKey>,
    ) -> Result<(), RenderError> {
        if !composed.is_empty() {
            let surface = self
                .surfaces
                .get(&id)
                .map_or(WORKING_FORMAT, |surf| surf.format);
            self.ensure_projective(&[surface, self.scratch_format, WORKING_FORMAT])?;
        }
        if !realize.is_empty() {
            self.ensure_projective(&[WORKING_FORMAT])?;
        }
        let available = self.projective_available(filters);
        let Some(surf) = self.surfaces.get_mut(&id) else {
            return Ok(());
        };
        let mut required = 0_u64;
        for key in &composed {
            required += realize.iter().find(|r| r.key == *key).map_or_else(
                || projective_entry(&surf.projective, *key).bytes(),
                projective::Realize::bytes,
            );
            if required > available {
                return Err(RenderError::ProjectiveUnsupported {
                    layer: key.layer,
                    reason: format!(
                        "the frame's projective images need {required} bytes; the GPU budget admits {available}"
                    ),
                });
            }
        }
        let (mut incoming_bytes, mut incoming_pictures) = (0_u64, 0_u64);
        for r in &realize {
            let old = surf
                .projective
                .get(&r.key.layer)
                .and_then(|entries| entries.iter().find(|entry| entry.matches(r.key)));
            if old.is_some_and(|entry| entry.fits(&r.levels)) {
                continue;
            }
            let growth = r
                .bytes()
                .saturating_sub(old.map_or(0, projective::Entry::bytes));
            incoming_bytes += growth;
            if r.picture.is_some() {
                incoming_pictures += growth;
            }
        }
        surf.composed = composed;
        // Release unused images before allocating their replacements, rather
        // than holding both sets until this frame has been encoded.
        self.evict_projective(filters, incoming_bytes, incoming_pictures);
        let surf = self.surfaces.get_mut(&id).expect("registered surface");
        for r in &realize {
            let entries = surf.projective.entry(r.key.layer).or_default();
            let slot = entries.iter().position(|e| e.matches(r.key));
            if let Some(entry) = slot.map(|i| &mut entries[i])
                && entry.fits(&r.levels)
            {
                entry.key = None;
                entry.picture.clone_from(&r.picture);
                continue;
            }
            let pipelines = self.projective.as_ref().expect("built above");
            surf.command_damage.forget_target(Target::Projected(r.key));
            let mut entry =
                projective::Entry::new(&self.device, pipelines, r.key.bucket, &r.levels, r.bytes());
            if r.picture.is_some() {
                // The share admitted what the driver said it would commit;
                // a texture committing more would overrun it unseen.
                let committed = resident::committed_bytes(&self.device, &entry.texture);
                assert!(
                    committed <= r.bytes(),
                    "picture image {:?} committed {committed} bytes; its admission counted {}",
                    r.levels[0],
                    r.bytes()
                );
            }
            entry.picture.clone_from(&r.picture);
            let bytes = entry.bytes();
            if let Some(i) = slot {
                let old = std::mem::replace(&mut entries[i], entry);
                diag::grow(
                    &self.device,
                    "projective image",
                    diag::Class::Target,
                    old.bytes(),
                    bytes,
                    0,
                    true,
                );
            } else {
                entries.push(entry);
                diag::create(&self.device, "projective image", bytes);
            }
        }
        surf.realized = realize;
        Ok(())
    }

    /// After surface `id`'s frame encoded: its realized images are current,
    /// and every image it composed was used this frame.
    fn finish_projective(&mut self, id: SurfaceId) {
        let frame = self.frame_count;
        let Some(surf) = self.surfaces.get_mut(&id) else {
            return;
        };
        for r in std::mem::take(&mut surf.realized) {
            let entry = projective_entry_mut(&mut surf.projective, r.key);
            entry.key = Some(r.cache);
            entry.deps = r.deps;
        }
        for key in &surf.composed {
            projective_entry_mut(&mut surf.projective, *key).last_used = frame;
        }
        for capture in surf
            .static_layers
            .values_mut()
            .filter_map(|entry| entry.capture.as_mut())
        {
            capture.dirty = false;
        }
    }

    /// Evicts least-recently-used local images until the retained set,
    /// together with the `incoming_bytes` about to be allocated, fits the
    /// budget, and retained picture images together with the
    /// `incoming_pictures` among them fit the picture share; the images
    /// each surface's latest frame composed are required and never evicted.
    fn evict_projective(
        &mut self,
        filters: &filter::Registry,
        incoming_bytes: u64,
        incoming_pictures: u64,
    ) {
        if incoming_bytes == 0
            && incoming_pictures == 0
            && self.surfaces.values().all(|s| s.projective.is_empty())
        {
            return;
        }
        let available = self
            .projective_available(filters)
            .saturating_sub(incoming_bytes);
        let mut total = self.projective_bytes();
        let mut pictures: u64 = self
            .surfaces
            .values()
            .flat_map(|surface| surface.projective.values().flatten())
            .filter(|entry| entry.picture.is_some())
            .map(projective::Entry::bytes)
            .sum();
        let picture_limit =
            (self.config.budget.gpu.0 / PICTURE_BUDGET_SHARE).saturating_sub(incoming_pictures);
        if total <= available && pictures <= picture_limit {
            return;
        }
        let mut optional: Vec<(u64, SurfaceId, projective::LocalKey)> = self
            .surfaces
            .iter()
            .flat_map(|(sid, surf)| {
                surf.projective.iter().flat_map(move |(layer, entries)| {
                    entries
                        .iter()
                        .map(move |e| (e.last_used, *sid, e.local_key(*layer)))
                        .filter(|(_, _, key)| !surf.composed.contains(key))
                })
            })
            .collect();
        optional.sort_unstable_by_key(|(last, ..)| *last);
        for (_, sid, key) in optional {
            if total <= available && pictures <= picture_limit {
                break;
            }
            if total <= available && key.picture.is_none() {
                continue;
            }
            let Some(entries) = self
                .surfaces
                .get_mut(&sid)
                .and_then(|surf| surf.projective.get_mut(&key.layer))
            else {
                continue;
            };
            if let Some(i) = entries.iter().position(|e| e.matches(key)) {
                let entry = entries.swap_remove(i);
                total -= entry.bytes();
                if entry.picture.is_some() {
                    pictures -= entry.bytes();
                }
                diag::retire(
                    &self.device,
                    diag::RetireArgs {
                        label: "projective image",
                        class: diag::Class::Target,
                        bytes: entry.bytes(),
                        used_in_latest_submit: false,
                        reason: "projective eviction",
                    },
                );
            }
        }
    }

    /// Presents every window surface with a pending present, returning
    /// the requests of the surfaces whose present must be retried.
    fn present_windows(&mut self, frame: &Frame<'_>) -> Result<FrameRedraw, RenderError> {
        let mut redraw = FrameRedraw::default();
        if self.presenter.is_none() {
            return Ok(redraw);
        }
        let currents: FxHashMap<ProducerId, &external::Slot> = self
            .producers
            .iter()
            .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
            .collect();
        for sf in frame.surfaces {
            let surface = self.surfaces.get_mut(&sf.id).expect("registered surface");
            // A headroom-only frame asks for a present without lowering
            // new content (#98). The front end marks `present_pending`
            // only on surfaces it reported as presenting
            // (`SurfaceInfo::presents`), so a pending present implies a
            // window here.
            surface.present_pending |= sf.present_pending;
            // A display move or a scale change re-runs the window's
            // output negotiation; it reconfigures only when the selected
            // pair moves. A headroom-only update never re-enumerates —
            // the host announces a move with `Surface::display_moved`,
            // since a move to a numerically identical display is
            // invisible in `Display`'s values (#98).
            let renegotiate =
                sf.display_moved || sf.display.scale.to_bits() != surface.display.scale.to_bits();
            surface.display = sf.display;
            if renegotiate {
                Self::reselect_surface(
                    self.planes.get_mut(&sf.id),
                    &self.adapter,
                    &self.device,
                    surface,
                )?;
            }
            if surface.present_pending {
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if surface.fast_pass == FastPassState::Ready {
                    surface.fast_pass = FastPassState::NeedsTransition;
                }
                // A dma-buf surface presents a fresh pool image per
                // presented frame; `Retry` keeps `present_pending` for the
                // next frame (#1687).
                #[cfg(target_os = "linux")]
                let exported = self
                    .exports
                    .get_mut(&sf.id)
                    .map(|export| {
                        export.present(
                            &self.device,
                            &self.queue,
                            self.presenter.as_mut().expect("checked above"),
                            (&surface.view, surface.storage_space),
                            sf.display.headroom,
                        )
                    })
                    .transpose()?;
                #[cfg(not(target_os = "linux"))]
                let exported = None;
                let presentation = match exported {
                    Some(presentation) => presentation,
                    None => Self::present_surface(
                        self.planes.get_mut(&sf.id),
                        self.plane_only.contains(&sf.id),
                        (
                            &self.device,
                            &self.queue,
                            self.presenter.as_mut().expect("checked above"),
                        ),
                        surface,
                        sf,
                        frame.time,
                        &currents,
                    )?,
                };
                surface.present_pending = presentation != planes::Presentation::Presented;
                if presentation == planes::Presentation::Presented {
                    for capture in surface
                        .static_layers
                        .values_mut()
                        .filter_map(|entry| entry.capture.as_mut())
                    {
                        capture.source = None;
                    }
                }
                if surface.present_pending
                    && let Some(system) = self.planes.get_mut(&sf.id)
                {
                    planes::SystemPlanes::withdraw_animations(system);
                }
                if presentation == planes::Presentation::Retry {
                    redraw.request(sf.id, surface.refresh);
                }
            }
            if !surface.present_pending
                && let Some(system) = self.planes.get_mut(&sf.id)
            {
                planes::SystemPlanes::animate(system, sf.tree, &surface.plan);
            }
        }
        Ok(redraw)
    }

    /// A display move or a scale change re-runs the window's output
    /// negotiation — the window's and the plane system's — which
    /// reconfigures only when the selected pair moves, and asks for a
    /// present either way.
    fn reselect_surface(
        system: Option<&mut planes::Platform>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        surface: &mut SurfaceState,
    ) -> Result<(), RenderError> {
        if let Some(window) = &mut surface.window {
            window
                .reselect(adapter, device)
                .map_err(|error| RenderError::Render(error.to_string()))?;
            surface.present_pending = true;
        }
        if let Some(system) = system {
            planes::SystemPlanes::reselect(system, adapter, device)
                .map_err(|error| RenderError::Render(error.to_string()))?;
            surface.present_pending = true;
        }
        Ok(())
    }

    /// Computes the disjoint painted device-pixel rectangles of each engine
    /// part (`part > 0`) in `frame` so Android region bands cover only what is
    /// actually drawn above embedded platform views.
    #[cfg(any(target_os = "android", test))]
    fn compute_part_painted(
        frame: &lower::Frame,
        part_painted: &mut [cherenkov::damage::Region],
        extent: (u32, u32),
    ) {
        for pass in &frame.passes {
            let lower::Target::Part(part) = pass.target else {
                continue;
            };
            if part == 0 {
                continue;
            }
            let Some(region) = part_painted.get_mut(part as usize) else {
                continue;
            };
            if pass.clear.is_some_and(|clear| clear[3] != 0.0) {
                region.add(
                    pass.region[0],
                    pass.region[1],
                    pass.region[2],
                    pass.region[3],
                );
            }
            for range in &pass.ranges {
                if range.gpu.is_some() {
                    region.add(
                        pass.region[0],
                        pass.region[1],
                        pass.region[2],
                        pass.region[3],
                    );
                    continue;
                }
                let start = range.instances.start as usize;
                let end = range.instances.end as usize;
                for instance in &frame.instances[start..end] {
                    let bounds = damage::clipped_bounds(instance, &frame.stops);
                    if !bounds.iter().all(|value| value.is_finite())
                        || bounds[2] <= bounds[0]
                        || bounds[3] <= bounds[1]
                    {
                        continue;
                    }
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "bounds are clamped non-negative before converting to device pixel extent"
                    )]
                    let (x0, y0, x1, y1) = (
                        (bounds[0].floor().max(0.0) as u32).min(extent.0),
                        (bounds[1].floor().max(0.0) as u32).min(extent.1),
                        (bounds[2].ceil().max(0.0) as u32).min(extent.0),
                        (bounds[3].ceil().max(0.0) as u32).min(extent.1),
                    );
                    if x1 > x0 && y1 > y0 {
                        region.add(x0, y0, x1 - x0, y1 - y0);
                    }
                }
            }
        }
    }

    /// Presents `sf`'s surface: through its plane system when it has one —
    /// the frame-swap refresh when this render admitted frames only, a
    /// full compose otherwise — and through the window presenter when it
    /// has none. A dma-buf surface presents through its export pool
    /// before this is reached.
    fn present_surface(
        system: Option<&mut planes::Platform>,
        frames_only: bool,
        present: (&wgpu::Device, &wgpu::Queue, &mut present::Presenter),
        surface: &mut SurfaceState,
        sf: &SurfaceFrame<'_>,
        time: FrameTime,
        currents: &FxHashMap<ProducerId, &external::Slot>,
    ) -> Result<planes::Presentation, RenderError> {
        let (device, queue, presenter) = present;
        if let Some(system) = system {
            // The frame's own `plane_frames` carries the update set —
            // admitted by this render's `plane_only`, so it cannot be
            // a stale frame's.
            if frames_only {
                // The frame's only change is new frames on these
                // promoted layers: present them alone, leaving every
                // part's shown buffer in place (#90).
                planes::SystemPlanes::refresh(
                    system,
                    plane_stack(surface, sf.tree, currents, sf.plane_frames),
                    time,
                )?;
                Ok(planes::Presentation::Presented)
            } else {
                let parts: Vec<_> = (0..surface.plan.parts())
                    .map(|n| planes::Part {
                        range: surface.part_ranges[n],
                        #[cfg(target_os = "android")]
                        damage: &surface.part_damage[n],
                        #[cfg(target_os = "android")]
                        painted: &surface.part_painted[n],
                        view: match n {
                            0 => &surface.view,
                            n => &surface.parts[n - 1].1,
                        },
                    })
                    .collect();
                let stack: Vec<_> = plane_stack(surface, sf.tree, currents, None).collect();
                planes::SystemPlanes::compose(
                    system,
                    planes::Composition {
                        #[cfg(target_os = "android")]
                        generation: surface.present_generation,
                        #[cfg(target_os = "android")]
                        vsync_id: time.vsync_id(),
                        device,
                        queue,
                        presenter,
                        size: surface.size,
                        display: sf.display,
                        parts: &parts,
                        storage_space: surface.storage_space,
                        planes: &stack,
                    },
                )
            }
        } else {
            surface
                .window
                .as_mut()
                .expect("pending window")
                .content(device, surface.part_ranges[0])
                .map_err(|error| RenderError::Render(error.to_string()))?;
            Ok(
                if presenter.present(
                    device,
                    queue,
                    surface.window.as_ref().expect("pending window"),
                    (&surface.view, surface.storage_space),
                    sf.display.headroom,
                )? {
                    planes::Presentation::Presented
                } else {
                    planes::Presentation::Retry
                },
            )
        }
    }

    fn coverage_options(&self) -> (Option<gpu_cov::CoverageLimit>, path::CoverageRoute) {
        let has_compute = self.shader_delivery.uses_storage_buffers()
            && self
                .adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
            && self.device.limits().max_compute_workgroups_per_dimension > 0
            && self
                .device
                .features()
                .contains(wgpu::Features::INDIRECT_FIRST_INSTANCE);
        #[cfg(test)]
        if let Some(route) = self.config.coverage_route {
            assert!(
                route != path::CoverageRoute::Gpu || has_compute,
                "forced GPU coverage requires compute and indirect first-instance support"
            );
            return (self.coverage_limit(has_compute), route);
        }
        (
            self.coverage_limit(has_compute),
            path::CoverageRoute::Automatic,
        )
    }

    /// The device's coverage binding limit, when it computes.
    fn coverage_limit(&self, has_compute: bool) -> Option<gpu_cov::CoverageLimit> {
        has_compute.then(|| gpu_cov::CoverageLimit::new(&self.device.limits()))
    }

    /// Commit raster storage before accepting optional picture images. Every
    /// revision lowers the picture allowance, rather than letting new images
    /// refill space just released by rejected images.
    fn lower_all(
        &mut self,
        filters: &mut filter::Registry,
        pending: &mut [Box<SurfaceState>],
        frames: &[&SurfaceFrame<'_>],
        inputs: &mut [projective::Inputs],
        prepared: FxHashMap<SurfaceId, Lowered>,
        results: &mut Vec<Result<Lowered, RenderError>>,
    ) {
        self.lower_batch(filters, pending, frames, inputs, prepared, results);
        loop {
            let mut has_pictures = false;
            for result in results.iter() {
                let Ok(lowered) = result else {
                    return;
                };
                if lowered.composed.iter().any(|key| key.picture.is_some()) {
                    has_pictures = true;
                    break;
                }
            }
            if !has_pictures {
                break;
            }
            let mut required = 0_u64;
            let mut pictures = Vec::with_capacity(pending.len());
            for (surf, result) in pending.iter().zip(results.iter()) {
                let mut picture_bytes = 0_u64;
                let Ok(lowered) = result else {
                    return;
                };
                for key in &lowered.composed {
                    let bytes = lowered.realize.iter().find(|r| r.key == *key).map_or_else(
                        || projective_entry(&surf.projective, *key).bytes(),
                        projective::Realize::bytes,
                    );
                    required += bytes;
                    if key.picture.is_some() {
                        picture_bytes += bytes;
                    }
                }
                pictures.push(picture_bytes);
            }
            let resident = self.resident_bytes(filters) + self.gpu_cov.planned_bytes()
                - self.gpu_cov.bytes()
                + pending
                    .iter()
                    .map(|surf| surf.gpu_bytes() - surf.projective_bytes())
                    .sum::<u64>();
            let available = self.config.budget.gpu.0.saturating_sub(resident);
            // The picture share is engine-wide: every surface's composed
            // pictures, those of surfaces outside this batch included, are
            // never evicted, so together they must fit it.
            let picture_excess = (pictures.iter().sum::<u64>() + self.composed_picture_bytes())
                .saturating_sub(self.config.budget.gpu.0 / PICTURE_BUDGET_SHARE);
            let mut excess = required.saturating_sub(available).max(picture_excess);
            if excess == 0 {
                break;
            }
            for (input, bytes) in inputs.iter_mut().zip(pictures).rev() {
                let reduction = excess.min(bytes);
                input.picture_bytes = input.picture_bytes.min(bytes - reduction);
                excess -= reduction;
                if excess == 0 {
                    break;
                }
            }
            for surf in pending.iter_mut() {
                for content in surf.layers.values_mut() {
                    content.discard_emissions();
                }
            }
            self.lower_batch(
                filters,
                pending,
                frames,
                inputs,
                FxHashMap::default(),
                results,
            );
        }
        // Publish every surface's working set before any allocation can evict
        // a cached image that a later surface is about to reuse.
        for (surf, result) in pending.iter_mut().zip(results.iter()) {
            if let Ok(lowered) = result {
                if lowered.composed.is_empty() {
                    surf.composed.clear();
                } else {
                    surf.composed.clone_from(&lowered.composed);
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated display scale fits f32"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "the scoped-thread and single-surface preparations share one batch commit"
    )]
    fn lower_batch(
        &mut self,
        filters: &mut filter::Registry,
        pending: &mut [Box<SurfaceState>],
        frames: &[&SurfaceFrame<'_>],
        inputs: &[projective::Inputs],
        mut prepared: FxHashMap<SurfaceId, Lowered>,
        results: &mut Vec<Result<Lowered, RenderError>>,
    ) {
        results.clear();
        let coverage_options = self.coverage_options();
        self.ready_planes(frames, pending);
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let preparation = &self.preparation;
        // The workers share the producers' current frames, not the
        // producers: a rendered producer's content is render-thread
        // state (`!Sync`), and a frame slot is all the lowering
        // reads anyway.
        let currents: FxHashMap<ProducerId, &external::Slot> = if self.producers.is_empty() {
            FxHashMap::default()
        } else {
            self.producers
                .iter()
                .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
                .collect()
        };
        let producers = &currents;
        if pending.len() > 1 {
            let group_maps: Vec<FxHashMap<u64, BackdropGroupInfo>> = pending
                .iter()
                .zip(frames.iter())
                .map(|(surf, sf)| surf.backdrop_info(filters, sf.display.scale as f32))
                .collect();
            let coverage_options = (
                coverage_options
                    .0
                    .map(|limit| limit.with_surface_share(pending.len())),
                coverage_options.1,
            );
            let (atlas, images, bitmaps, device, fonts_gen) = (
                &self.atlas,
                &self.images,
                &self.bitmaps,
                &self.device,
                self.fonts_gen,
            );
            let text = &self.text_layouts;
            // `FontData`'s COLR cache is a `RefCell` — !Sync — so
            // each worker moves in its own snapshot built here.
            let snapshots: Vec<FxHashMap<u64, FontData>> = pending
                .iter()
                .map(|_| {
                    self.fonts
                        .iter()
                        .map(|(id, f)| (*id, f.snapshot()))
                        .collect()
                })
                .collect();
            let outputs = std::thread::scope(|s| {
                pending
                    .iter_mut()
                    .zip(snapshots)
                    .zip(frames)
                    .zip(group_maps.iter().zip(inputs).zip(self.ready_sets.iter()))
                    .map(|(((surf, fonts), frame), ((groups, inputs), ready))| {
                        let mut prepared = prepared.remove(&frame.id).unwrap_or_default();
                        s.spawn(move || {
                            let result = Self::lower_content(
                                #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
                                preparation,
                                surf,
                                frame,
                                GlyphResources {
                                    atlas,
                                    fonts: &fonts,
                                    fonts_gen,
                                    text,
                                    images,
                                    bitmaps,
                                    producers,
                                    device,
                                },
                                groups,
                                inputs,
                                ready,
                                coverage_options,
                                &mut prepared,
                            );
                            (result.map(|()| prepared), fonts)
                        })
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                    .collect::<Vec<_>>()
            });
            results.extend(outputs.into_iter().map(|(result, fonts)| {
                for (id, font) in fonts {
                    self.fonts[&id].merge_bounds(font);
                }
                result
            }));
        } else {
            let empty_groups = FxHashMap::default();
            let single_groups = pending.first().zip(frames.first()).and_then(|(surf, sf)| {
                if surf.backdrop_groups.is_empty() {
                    None
                } else {
                    Some(surf.backdrop_info(filters, sf.display.scale as f32))
                }
            });
            let groups = single_groups.as_ref().unwrap_or(&empty_groups);
            results.extend(
                pending
                    .iter_mut()
                    .zip(frames)
                    .zip(inputs.iter().zip(self.ready_sets.iter()))
                    .map(|((surf, frame), (inputs, ready))| {
                        let mut prepared = prepared.remove(&frame.id).unwrap_or_default();
                        Self::lower_content(
                            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
                            preparation,
                            surf,
                            frame,
                            GlyphResources {
                                atlas: &self.atlas,
                                fonts: &self.fonts,
                                fonts_gen: self.fonts_gen,
                                text: &self.text_layouts,
                                images: &self.images,
                                bitmaps: &self.bitmaps,
                                producers,
                                device: &self.device,
                            },
                            groups,
                            inputs,
                            ready,
                            coverage_options,
                            &mut prepared,
                        )
                        .map(|()| prepared)
                    }),
            );
        }
        // The batch's pending rasters commit transactionally
        // (#169 A3): a dry run decides fit / repack / recycle before any
        // placement or upload happens, so a failed placement never
        // enqueues uploads into an atlas the same preparation abandons.
        self.commit_rasters(pending, results);
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "validated display scale fits f32"
    )]
    fn lower_batch(
        &mut self,
        filters: &mut filter::Registry,
        pending: &mut [Box<SurfaceState>],
        frames: &[&SurfaceFrame<'_>],
        inputs: &[projective::Inputs],
        mut prepared: FxHashMap<SurfaceId, Lowered>,
        results: &mut Vec<Result<Lowered, RenderError>>,
    ) {
        results.clear();
        let mut coverage_options = self.coverage_options();
        if pending.len() > 1 {
            coverage_options.0 = coverage_options
                .0
                .map(|limit| limit.with_surface_share(pending.len()));
        }
        let group_maps: Vec<FxHashMap<u64, BackdropGroupInfo>> = pending
            .iter()
            .zip(frames.iter())
            .map(|(surf, sf)| surf.backdrop_info(filters, sf.display.scale as f32))
            .collect();
        self.ready_planes(frames, pending);
        let currents: FxHashMap<ProducerId, &external::Slot> = self
            .producers
            .iter()
            .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
            .collect();
        let producers = &currents;
        results.extend(
            pending
                .iter_mut()
                .zip(frames)
                .zip(group_maps.iter().zip(inputs).zip(self.ready_sets.iter()))
                .map(|((surf, frame), ((groups, inputs), ready))| {
                    let mut prepared = prepared.remove(&frame.id).unwrap_or_default();
                    Self::lower_content(
                        surf,
                        frame,
                        GlyphResources {
                            atlas: &self.atlas,
                            fonts: &self.fonts,
                            fonts_gen: self.fonts_gen,
                            text: &self.text_layouts,
                            images: &self.images,
                            bitmaps: &self.bitmaps,
                            producers,
                            device: &self.device,
                        },
                        groups,
                        inputs,
                        ready,
                        coverage_options,
                        &mut prepared,
                    )
                    .map(|()| prepared)
                }),
        );
        // The batch's pending rasters commit transactionally
        // (#169 A3): a dry run decides fit / repack / recycle before any
        // placement or upload happens, so a failed placement never
        // enqueues uploads into an atlas the same preparation abandons.
        self.commit_rasters(pending, results);
    }

    // `#[inline(never)]` keeps a symbol for the Callgrind gate's root lookup
    // (`bench/scripts/ir_gate.py`).
    /// Whether a surface needs a render for reasons outside the frame's
    /// commits: an active filter, a producer's new content, a stale
    /// projective image, or an animated shader texture.
    fn wants_redraw(&self, filters: &filter::Registry, surface: &SurfaceState) -> bool {
        surface
            .frame
            .filters
            .iter()
            .any(|(_, id)| filters.wants_redraw(*id))
            || surface.content_wants_redraw(&self.producers)
            || surface.projective_wants_redraw(filters, &self.shaders, &self.producers)
            || surface
                .shader_textures
                .keys()
                .any(|key| self.shaders.is_time_dependent(key))
    }

    /// Prepare native-plane content before admission and output classification.
    /// The normal lowering consumes these rasters and command counts, so early
    /// preparation neither repeats work nor loses its transactional uploads.
    fn prepare_plane_content(
        &mut self,
        frame: &Frame<'_>,
    ) -> Result<FxHashMap<SurfaceId, Lowered>, RenderError> {
        let mut prepared = FxHashMap::default();
        if !<planes::Platform as planes::Compositor>::CAPTURES {
            return Ok(prepared);
        }
        for sf in frame.surfaces {
            let surf = self.surfaces.get_mut(&sf.id).expect("registered surface");
            if !surf.promotes || !sf.changed {
                continue;
            }
            let mut lowered = Lowered::default();
            for content in surf.layers.values_mut() {
                lowered.commands += content
                    .retained
                    .prepare(
                        &mut prepared::Lowerer {
                            fonts: &self.fonts,
                            images: &self.images,
                            pending: &mut lowered.pending,
                        },
                        &self.text_layouts,
                    )?
                    .commands;
            }
            if lowered.commands != 0 {
                prepared.insert(sf.id, lowered);
            }
        }
        Ok(prepared)
    }

    /// Observe content lifetimes without outlining glyphs until admission.
    /// Periodic changes must outlive their previous quiet interval before
    /// another capture is admitted.
    fn observe_static(&mut self, sf: &SurfaceFrame<'_>) -> Result<(), RenderError> {
        let surf = self.surfaces.get_mut(&sf.id).expect("registered surface");
        if !surf.promotes || !<planes::Platform as planes::Compositor>::CAPTURES {
            return Ok(());
        }
        let scale_changed = sf.display.scale.to_bits() != surf.display.scale.to_bits();
        let output_changed =
            scale_changed || sf.display.headroom.to_bits() != surf.display.headroom.to_bits();
        if output_changed {
            for entry in surf.static_layers.values_mut() {
                if scale_changed
                    || (cfg!(not(target_vendor = "apple"))
                        && entry.range == present::ColorRange::HighDynamicRange)
                {
                    entry.capture = None;
                    surf.plan_dirty = true;
                }
            }
        }
        if !sf.changed && !output_changed {
            return Ok(());
        }
        let resources = (self.images_gen, self.image_replacements);
        surf.static_layers
            .retain(|layer, _| surf.layers.contains_key(layer));
        surf.static_walk.clear();
        surf.static_walk
            .push((sf.tree.root(), kurbo::Affine::IDENTITY));
        while let Some((layer, parent)) = surf.static_walk.pop() {
            let node = sf.tree.layer(layer);
            if sf.tree.projective_pose(layer).is_some() {
                continue;
            }
            let space = parent * node.content_transform();
            surf.static_walk
                .extend(node.children.iter().map(|&child| (child, space)));
            if !node.children.is_empty() {
                surf.static_layers.remove(&layer);
                continue;
            }
            let Some(content) = surf.layers.get(&layer) else {
                continue;
            };
            let stamp = sf.tree.content_stamp(layer);
            // The transformed unit circle's major radius is the largest
            // singular value. Capture at the actual device density.
            let radii = kurbo::Ellipse::from_affine(space).radii();
            let density = radii.x.max(radii.y);
            // A replacement is unprepared until this frame lowers it. The
            // lifetime still has to be recorded: deleting the observation
            // admits the following interval from the initial threshold.
            let Some((ops, source)) = content.retained.current() else {
                let forget = if let Some(entry) = surf.static_layers.get_mut(&layer) {
                    if entry.stamp != stamp || entry.resources != resources {
                        entry.change(stamp, resources);
                        entry.density = density;
                        false
                    } else {
                        true
                    }
                } else {
                    false
                };
                if forget {
                    surf.static_layers.remove(&layer);
                }
                continue;
            };
            let entry = surf
                .static_layers
                .entry(layer)
                .or_insert_with(|| planes::static_layer::Observation::new(stamp, resources));
            let quiet = entry.observe(stamp, resources, density);
            if entry.quiet_frames == 1 {
                entry.range = content_range::of_ops(ops, &self.images);
            }
            let admit = if entry.range == present::ColorRange::HighDynamicRange {
                entry.quiet_frames == 1
            } else {
                quiet
            };
            if admit {
                entry.domain = planes::static_layer::domain(
                    ops,
                    source,
                    &self.fonts,
                    density,
                    self.max_texture,
                )?;
            }
        }
        Ok(())
    }

    /// Admit external-frame or promoted-pose updates only when the native
    /// stack and all engine-composited content stay unchanged.
    fn plane_only_frames(&mut self, filters: &filter::Registry, sf: &SurfaceFrame<'_>) -> bool {
        if sf.present_pending || sf.display_moved {
            return false;
        }
        let Some(surface) = self.surfaces.get(&sf.id) else {
            return false;
        };
        if surface.plan_dirty {
            return false;
        }
        if !surface.promotes || surface.present_pending || self.wants_redraw(filters, surface) {
            return false;
        }
        let Some(system) = self.planes.get_mut(&sf.id) else {
            return false;
        };
        // The committed plan judged only the candidates the platform
        // reported ready; the check must see the same offered set — a
        // pending candidate is no plan change, a newly ready one is.
        let currents: FxHashMap<ProducerId, &external::Slot> = self
            .producers
            .iter()
            .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
            .collect();
        let candidates = plane_candidates(surface, sf.tree, &currents, &mut self.candidates);
        let installed = plane_frames(surface, &currents, &mut self.candidate_frames);
        planes::SystemPlanes::prepare(system, candidates, installed, &mut self.ready);
        self.candidate_frames.clear();
        if let Some(frames) = sf.plane_frames {
            return planes::frames_only::<planes::Platform>(
                &surface.plan,
                sf.tree,
                sf.storage_space,
                &self.candidates,
                &self.ready,
                frames,
                &mut self.plan_scratch,
            );
        }
        if surface.plan.planes.is_empty()
            || (surface.plane_clear, surface.plane_size) != (sf.clear, sf.size)
            || surface.storage_space != sf.storage_space
            || surface.display.scale.to_bits() != sf.display.scale.to_bits()
            || surface.plan.planes.iter().any(|plane| {
                !self.candidates.contains_key(&plane.layer)
                    || !sf.tree.layer(plane.layer).children.is_empty()
            })
            || surface.plane_resources
                != (self.images_gen, self.image_replacements, surface.interop)
            || sf.tree.composition_stamp(|layer| {
                surface.plan.planes.iter().any(|plane| plane.layer == layer)
            }) != surface.plane_stamp
        {
            return false;
        }
        planes::plan_with::<planes::Platform>(
            sf.tree,
            sf.storage_space,
            &self.candidates,
            &self.ready,
            &mut self.plan_scratch,
            &mut self.next_plan,
        );
        let next = &self.next_plan;
        if next.trailing != surface.plan.trailing
            || next.planes.len() != surface.plan.planes.len()
            || !next.planes.iter().zip(&surface.plan.planes).all(|(a, b)| {
                (a.layer, a.size, a.raster, a.source) == (b.layer, b.size, b.raster, b.source)
            })
        {
            return false;
        }
        std::mem::swap(
            &mut self
                .surfaces
                .get_mut(&sf.id)
                .expect("registered surface")
                .plan,
            &mut self.next_plan,
        );
        true
    }

    fn include_ready_planes<'a>(
        &mut self,
        frame: &Frame<'a>,
        dirty: &mut Vec<&'a SurfaceFrame<'a>>,
    ) {
        for sf in frame.surfaces {
            if dirty.iter().any(|seen| seen.id == sf.id) {
                continue;
            }
            let Some(surface) = self.surfaces.get(&sf.id) else {
                continue;
            };
            if !surface.promotes {
                // A hosted layer the surface could not place keeps failing
                // its renders until it is gone.
                if surface.plan_dirty {
                    dirty.push(sf);
                }
                continue;
            }
            let Some(system) = self.planes.get_mut(&sf.id) else {
                continue;
            };
            let currents: FxHashMap<ProducerId, &external::Slot> = self
                .producers
                .iter()
                .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
                .collect();
            let candidates = plane_candidates(surface, sf.tree, &currents, &mut self.candidates);
            let frames = plane_frames(surface, &currents, &mut self.candidate_frames);
            planes::SystemPlanes::groom_with_frames(system, candidates, frames);
            self.candidate_frames.clear();
            if surface.plan_dirty || planes::SystemPlanes::wants_plan(system) {
                dirty.push(sf);
            }
        }
    }

    /// Per-surface the candidates whose plane can show a frame now,
    /// filled into `self.ready_sets` (kept between renders, so the sets
    /// allocate nothing steady-state): `SystemPlanes::prepare` queues
    /// each new candidate's realization and reports it ready once done;
    /// a candidate it does not report keeps compositing in-engine this
    /// frame.
    fn ready_planes(&mut self, frames: &[&SurfaceFrame<'_>], pending: &[Box<SurfaceState>]) {
        let any_promotes = pending.iter().any(|surf| surf.promotes);
        if !any_promotes {
            for i in 0..frames.len() {
                if self.ready_sets.len() == i {
                    self.ready_sets.push(FxHashSet::default());
                } else {
                    self.ready_sets[i].clear();
                }
            }
            return;
        }
        let currents: FxHashMap<ProducerId, &external::Slot> = if self.producers.is_empty() {
            FxHashMap::default()
        } else {
            self.producers
                .iter()
                .filter_map(|(id, producer)| producer.current().map(|slot| (*id, slot)))
                .collect()
        };
        let (ready_sets, planes, candidates, candidate_frames) = (
            &mut self.ready_sets,
            &mut self.planes,
            &mut self.candidates,
            &mut self.candidate_frames,
        );
        let producers = &currents;
        for (i, (sf, surf)) in frames.iter().zip(pending.iter()).enumerate() {
            if ready_sets.len() == i {
                ready_sets.push(FxHashSet::default());
            }
            if !surf.promotes {
                ready_sets[i].clear();
                continue;
            }
            let candidates = plane_candidates(surf, sf.tree, producers, candidates);
            let frames = plane_frames(surf, producers, candidate_frames);
            if let Some(system) = planes.get_mut(&sf.id) {
                planes::SystemPlanes::prepare(system, candidates, frames, &mut ready_sets[i]);
            } else {
                let ready = &mut ready_sets[i];
                ready.clear();
                ready.extend(candidates.keys().copied());
            }
            candidate_frames.clear();
        }
    }

    /// The first hosted layer `surf` cannot place this frame, with the
    /// rule it fails. Content shown only on a plane is never composited
    /// instead: such a layer fails the render, and every render after it
    /// until the layer is placeable or gone.
    fn unplaced(surf: &SurfaceState, tree: &cherenkov::SurfaceTree) -> Option<(LayerId, String)> {
        if surf.promotes {
            surf.plan
                .unplaced
                .first()
                .map(|(layer, cause)| (*layer, cause.to_string()))
        } else if surf.hosted.is_empty() {
            None
        } else {
            planes::first_in_paint_order(tree, |layer| surf.hosted.contains_key(&layer)).map(
                |layer| {
                    (
                        layer,
                        "the surface has no system-compositor parent".to_owned(),
                    )
                },
            )
        }
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "one surface's prepared inputs and lowering resources"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "one surface transaction assembles local images before composition"
    )]
    fn lower_content(
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        preparation: &PreparationPool,
        surf: &mut SurfaceState,
        frame: &SurfaceFrame<'_>,
        resources: GlyphResources<'_>,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        inputs: &projective::Inputs,
        ready: &FxHashSet<LayerId>,
        coverage_options: (Option<gpu_cov::CoverageLimit>, path::CoverageRoute),
        lowered: &mut Lowered,
    ) -> Result<(), RenderError> {
        surf.frame.reset();
        surf.plan_dirty = false;
        if surf.promotes {
            let mut candidates = FxHashMap::default();
            plane_candidates(surf, frame.tree, resources.producers, &mut candidates);
            surf.plan = planes::plan::<planes::Platform>(
                frame.tree,
                frame.storage_space,
                &candidates,
                ready,
            );
        } else if !surf.plan.planes.is_empty()
            || !surf.plan.rejected.is_empty()
            || !surf.plan.unplaced.is_empty()
        {
            surf.plan = planes::Plan::default();
        }
        if let Some((layer, reason)) = Self::unplaced(surf, frame.tree) {
            surf.plan_dirty = true;
            return Err(RenderError::Unplaceable { layer, reason });
        }
        if surf.promotes {
            for plane in &surf.plan.planes {
                tracing::debug!(target: "cherenkov::planes", layer = ?plane.layer, decision = "promoted", "plane decision");
            }
            for (layer, why) in &surf.plan.rejected {
                tracing::debug!(target: "cherenkov::planes", layer = ?layer, decision = ?why, "plane decision");
            }
        }
        surf.plane_stamp = if surf.plan.planes.is_empty() {
            0
        } else {
            frame.tree.composition_stamp(|layer| {
                surf.plan.planes.iter().any(|plane| plane.layer == layer)
            })
        };
        surf.plane_clear = frame.clear;
        surf.plane_size = frame.size;
        surf.storage_space = frame.storage_space;
        // Lowering borrows `layers` immutably while mutating `frame`;
        // taking the map out keeps the two borrows disjoint.
        let mut layers = std::mem::take(&mut surf.layers);
        let result = {
            let glyphs = GlyphContext {
                atlas: resources.atlas,
                live_stamp: resources.atlas.live_stamp(),
                fonts: resources.fonts,
                images: resources.images,
                bitmaps: resources.bitmaps,
                content: &surf.bindings,
            };
            // The GPU coverage route gates on the device's compute
            // capability (issue #2543, scope item 7): the lowering
            // carries the adapter's flag so the #2546 route hook cannot
            // route a compute-less device.
            let mut lowering = Lowering::new(
                &mut surf.frame,
                surf.size,
                &mut surf.anchor_scratch,
                &mut surf.raster_scratch,
                coverage_options.0,
            );
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            let _ = lowering.preparation.insert(preparation);
            lowering.coverage_route = coverage_options.1;
            lowering.pending = std::mem::take(&mut lowered.pending);
            if !lowering.pending.is_empty() {
                lowering.sync_pending_gpu_arena();
            }
            let result = lowering
                .prepare(&mut layers, &glyphs, resources.text, resources.fonts_gen)
                .and_then(|pictures| {
                    for placement in &surf.plan.planes {
                        if let Some(entry) = surf.static_layers.get(&placement.layer)
                            && entry.capture.as_ref().is_none_or(|capture| capture.dirty)
                        {
                            lowering.run_plane(
                                frame.tree,
                                &mut layers,
                                &glyphs,
                                groups,
                                placement.layer,
                                entry.domain.expect("a static candidate has a domain"),
                            )?;
                        }
                    }
                    let placed = Self::lower_projective(
                        &mut lowering,
                        frame,
                        &mut layers,
                        (&glyphs, groups),
                        (&surf.projective, inputs, surf.size),
                        lowered,
                    )?;
                    if pictures {
                        return Self::run_pictures(
                            &mut lowering,
                            frame,
                            &mut layers,
                            (&glyphs, groups, resources.device),
                            (&surf.projective, inputs, &surf.plan),
                            placed,
                            lowered,
                        );
                    }
                    lowering.run(
                        frame.tree,
                        &mut layers,
                        (frame.clear, frame.storage_space),
                        &glyphs,
                        groups,
                        placed,
                        &surf.plan,
                    )
                });
            lowered.commands += lowering.commands_lowered;
            lowered.layers = lowering.layers_composed;
            lowered.glyphs = lowering.glyphs_rasterized();
            lowered.paths = lowering.paths_rasterized();
            lowered.cell_patches = std::mem::take(&mut lowering.cell_patches);
            lowered.emission_patches = std::mem::take(&mut lowering.emission_patches);
            lowered.mask_patches = std::mem::take(&mut lowering.mask_patches);
            lowered.pending = std::mem::take(&mut lowering.pending);
            lowered.path_arena = std::mem::take(&mut lowering.path_arena);
            lowered.has_volatile_glyphs = lowering.has_volatile_glyphs;
            result
        };
        if result.is_ok() && (surf.promotes || surf.window.is_some() || surf.ranges.is_some()) {
            surf.classify_parts(frame, &mut layers, resources.images);
        }
        surf.layers = layers;
        if surf.frame.content.len() > 1 {
            surf.frame.content.sort_unstable_by_key(|(id, _)| id.raw());
        }
        if surf.frame.external.len() > 1 {
            surf.frame.external.sort_unstable_by_key(|id| id.raw());
            surf.frame.external.dedup();
        }
        result
    }

    /// Runs the surface walk of content holding a retained picture: admits
    /// picture images into the local-image budget the projective layers left,
    /// and records the picture images the walk realizes and composes.
    #[inline(never)]
    fn run_pictures<'a>(
        lowering: &mut Lowering<'a>,
        frame: &SurfaceFrame<'_>,
        layers: &mut FxHashMap<LayerId, ContentData>,
        (glyphs, groups, device): (
            &GlyphContext<'_>,
            &FxHashMap<u64, BackdropGroupInfo>,
            &'a wgpu::Device,
        ),
        (retained, inputs, plan): (
            &'a FxHashMap<LayerId, Vec<projective::Entry>>,
            &'a projective::Inputs,
            &planes::Plan,
        ),
        placed: FxHashMap<LayerId, projective::Placement>,
        lowered: &mut Lowered,
    ) -> Result<(), RenderError> {
        let projective_bytes: u64 = lowered
            .composed
            .iter()
            .map(|key| {
                lowered.realize.iter().find(|r| r.key == *key).map_or_else(
                    || projective_entry(retained, *key).bytes(),
                    projective::Realize::bytes,
                )
            })
            .sum();
        lowering.pictures = Some(lower::PictureInputs::new(
            (retained, inputs, device),
            inputs
                .picture_bytes
                .min(inputs.limits.max_bytes.saturating_sub(projective_bytes)),
            layers,
        ));
        let result = lowering.run(
            frame.tree,
            layers,
            (frame.clear, frame.storage_space),
            glyphs,
            groups,
            placed,
            plan,
        );
        let mut pictures = lowering
            .pictures
            .take()
            .expect("the surface walk restores its picture inputs");
        lowered.realize.append(&mut pictures.realize);
        lowered.composed.append(&mut pictures.composed);
        result
    }

    /// Plans the surface's projective layers and lowers the local image of
    /// every visible one without a current retained image, innermost
    /// first, into the frame ahead of the surface walk. Returns the
    /// placements composed directly into the surface; `lowered` records
    /// the images realized and composed.
    fn lower_projective(
        lowering: &mut Lowering<'_>,
        frame: &SurfaceFrame<'_>,
        layers: &mut FxHashMap<LayerId, ContentData>,
        (glyphs, groups): (&GlyphContext<'_>, &FxHashMap<u64, BackdropGroupInfo>),
        (retained, inputs, size): (
            &FxHashMap<LayerId, Vec<projective::Entry>>,
            &projective::Inputs,
            (u32, u32),
        ),
        lowered: &mut Lowered,
    ) -> Result<FxHashMap<LayerId, projective::Placement>, RenderError> {
        let tree = frame.tree;
        let mut placed: FxHashMap<Option<LayerId>, FxHashMap<LayerId, projective::Placement>> =
            FxHashMap::default();
        for plan in cherenkov::lowering::projective::plan(tree, size, inputs.limits)? {
            let Some(image) = plan.image else { continue };
            let nested = placed.remove(&Some(plan.layer)).unwrap_or_default();
            let key = projective::LocalKey {
                layer: plan.layer,
                picture: None,
                bucket: projective::bucket(image.density),
            };
            let cache = projective::Key::new(
                &image,
                cherenkov::BlendSpace::Linear,
                tree.content_stamp(plan.layer),
                inputs.replacements,
            );
            let current = !inputs.stale.contains(&key)
                && retained.get(&plan.layer).is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|e| e.matches(key) && e.key == Some(cache))
                });
            if !current {
                let (filters, passes) = (
                    lowering.frame().filters.len(),
                    lowering.frame().passes.len(),
                );
                lowering.run_local(
                    tree,
                    layers,
                    glyphs,
                    groups,
                    (plan.layer, image.local_to_texel, key),
                    image.size,
                    nested,
                )?;
                let lowered_frame = lowering.frame();
                let last = lowered_frame.passes.len() - 1;
                let deps = projective::Deps::of(lowered_frame, filters, passes, inputs.interop);
                lowering.push_mips(last, key);
                lowered.realize.push(projective::Realize {
                    picture: None,
                    key,
                    cache,
                    bytes: projective::mip_bytes(&image.levels),
                    levels: image.levels.clone(),
                    deps,
                });
            }
            lowered.composed.push(key);
            placed
                .entry(plan.parent)
                .or_default()
                .insert(plan.layer, projective::Placement::new(key, &image));
        }
        Ok(placed.remove(&None).unwrap_or_default())
    }

    /// Over budget, drops every mask texture no retained frame references:
    /// bind groups and frames holding one keep it alive by key.
    fn evict_dead_mask_textures(&mut self) {
        if !self.atlas.mask_textures_over_budget() {
            return;
        }
        let live: FxHashSet<u64> = self
            .surfaces
            .values()
            .flat_map(|surf| surf.frame.passes.iter())
            .flat_map(|pass| pass.ranges.iter())
            .filter_map(|range| range.mask)
            .collect();
        let gen_before = self.atlas.mask_texture_generation();
        self.atlas
            .evict_mask_textures(&self.device, |key| live.contains(&key));
        if self.atlas.mask_texture_generation() == gen_before {
            return;
        }
        // #169 A4: unsubmitted bind groups holding an evicted view are
        // obsolete — drop them now rather than at the next encode.
        let mask_gen = self.atlas.mask_texture_generation();
        let images_gen = self.images_gen;
        for surf in self.surfaces.values_mut() {
            retire_binds1(
                surf,
                &self.device,
                images_gen,
                mask_gen,
                "mask texture evict",
                |key| key.3.is_some_and(|mask| !live.contains(&mask)),
            );
        }
    }

    /// Commits every surface's pending rasters transactionally
    /// (#169 A3). The shelves this lowering's hits live on are marked
    /// first so no placement can evict them; [`Atlas::plan`] then
    /// dry-runs all placements against shelf metadata alone. A `Resize`
    /// verdict repacks surviving coverage into the target shape and
    /// remaps this batch's references (#3302); an exhausted repack
    /// exhausts the batch rather than discard it. When even a repacked
    /// atlas cannot hold the batch the commit reclaims cold shelves in
    /// place, so surviving entries — and the retained emissions
    /// referencing them — stay valid (#119). The upload batches the
    /// committed cells into one `write_texture` per newly allocated
    /// shelf region.
    // `never` so Callgrind can attribute the commit path's inclusive
    // cost — the one-per-frame call boundary is free evidence (#119).
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        reason = "keeps the zero-pending fast path and single apply_pending call site in one Callgrind root"
    )]
    fn commit_rasters(
        &mut self,
        pending: &mut [Box<SurfaceState>],
        results: &mut [Result<Lowered, RenderError>],
    ) {
        // The frame's GPU coverage context restarts with its lowers
        // (issue #2543).
        self.gpu_cov.begin_frame(cherenkov::Instant::now());
        // Evaluate shrink pacing once per commit without spilling its flag
        // across the empty-results scan on the streaming fast path.
        let check_shrink = if results.iter().all(|r| {
            r.as_ref().is_ok_and(|l| {
                l.pending.is_empty() && l.cell_patches.is_empty() && l.mask_patches.is_empty()
            })
        }) {
            let check = self.atlas.should_check_shrink();
            if !check
                && pending
                    .iter()
                    .all(|surf| surf.layers.values().all(lower::ContentData::is_streaming))
            {
                self.gpu_cov.settle(false);
                self.atlas.begin_empty_commit();
                return;
            }
            check
        } else {
            self.atlas.should_check_shrink()
        };
        let rasters: Vec<&glyph::PendingRaster> = results
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .flat_map(|l| l.pending.iter())
            .collect();
        // The frame's live GPU-coverage entries touch before any miss
        // may allocate, so an eviction can never take a block this
        // frame draws (water-rs/waterui#3081).
        let mut draws_coverage = false;
        for raster in &rasters {
            if let glyph::PendingRaster::GpuPath { draw, .. } = raster {
                self.gpu_cov.touch_draw(draw);
                draws_coverage = true;
            }
        }
        // One eviction and compaction pass per commit, ahead of every
        // miss's allocation.
        self.gpu_cov.settle(draws_coverage);
        let n_cells: usize = if tracing::enabled!(tracing::Level::DEBUG) {
            rasters.iter().map(|r| r.cell_count()).sum()
        } else {
            0
        };
        // A frame whose batch places strictly needs no replay pins and
        // no eviction, so no emission scan and no touch decoding runs —
        // the commit's work scales with what changed, not what stays
        // retained (#119).
        let mut touches_len = 0usize;
        // `plan` also decides whether a paged atlas may release pages (#211);
        // pace those shrink probes so steady-state paged frames still take the
        // strict fast path without scanning retained emissions every frame.
        let has_atlas_rasters = rasters
            .iter()
            .any(|r| !matches!(r, glyph::PendingRaster::GpuPath { .. }));
        let plan_dbg = if !check_shrink && (!has_atlas_rasters || self.atlas.fits_strict(&rasters))
        {
            if has_atlas_rasters {
                self.atlas.begin_commit(&[]);
            } else {
                self.atlas.begin_empty_commit();
            }
            "fits"
        } else {
            let mut touches = std::mem::take(&mut self.commit_touches);
            touches.clear();
            touches_len = self.replay_pins(pending, results, &mut touches);
            self.atlas.begin_commit(&touches);
            touches.clear();
            self.commit_touches = touches;
            match self.atlas.plan(&rasters) {
                glyph::AtlasPlan::Fits | glyph::AtlasPlan::FitsEviction => "fits-eviction",
                glyph::AtlasPlan::Resize(size, pages) => {
                    if !self.repack_atlas(size, pages, pending, results) {
                        return;
                    }
                    "relocated"
                }
                glyph::AtlasPlan::Recycle => {
                    // Bounded in-place eviction makes room instead of a
                    // wholesale clear: the commit below reclaims shelves
                    // nothing touched until the batch places or nothing
                    // untouchable remains, then exhausts the first surface
                    // whose raster still does not fit (#119).
                    "exhaust-candidate"
                }
            }
        };
        if plan_dbg != "fits" {
            self.atlas.enable_evicting();
        }
        // The upload consumes its batch and returns the emptied
        // container, so `commit_writes` always comes back empty and the
        // next commit refills the same lists (#2671).
        let mut writes = std::mem::take(&mut self.commit_writes);
        let mut failed = None;
        for (i, (surf, result)) in pending.iter_mut().zip(results.iter_mut()).enumerate() {
            match result {
                // A failed lowering leaves whatever retained mutations
                // its leaves already made — pending cells indexing a
                // raster list that never applies. Those emissions must
                // not survive to hit next frame (#119).
                Err(_) => Self::discard_surface(surf),
                Ok(lowered) => match self.apply_pending(surf, lowered, &mut writes) {
                    Ok(()) => {}
                    Err(e) => {
                        *result = Err(match e {
                            RenderError::AtlasFull => RenderError::AtlasExhausted,
                            other => other,
                        });
                        failed = Some(i);
                        break;
                    }
                },
            }
        }
        // An apply that stopped midway leaves the pending cells of
        // every unapplied surface pointing at rasters that never
        // landed — drop their retained emissions wholesale so the
        // next frame re-lowers rather than composes unplaced cells
        // (#119).
        if let Some(i) = failed {
            Self::discard_unapplied(&mut pending[i..], &mut results[i..]);
        }
        let evicted = if plan_dbg == "fits" {
            Vec::new()
        } else {
            self.atlas.take_evicted()
        };
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                evictions = evicted.len(),
                evicted_bytes = evicted.iter().map(|e| e.0).sum::<u64>(),
                plan = ?plan_dbg,
                pending_cells = n_cells,
                touches = touches_len,
                occupancy = ?self.atlas.occupancy(),
                "atlas commit"
            );
        }
        for (bytes, used_in_latest_submit) in evicted {
            diag::retire(
                &self.device,
                diag::RetireArgs {
                    label: "glyph atlas",
                    class: diag::Class::Atlas,
                    bytes,
                    used_in_latest_submit,
                    reason: "atlas evict",
                },
            );
        }
        self.commit_writes = if writes.is_empty() {
            writes.clear();
            writes
        } else {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            {
                let can_inline = pending.len() == 1
                    && !pending[0].promotes
                    && pending[0].format != wgpu::TextureFormat::Rgba32Float
                    && pending[0].frame.passes.len() == 1
                    && pending[0].frame.shadows.is_empty()
                    && pending[0].frame.filters.is_empty()
                    && pending[0].frame.reduces.is_empty()
                    && pending[0].frame.mips.is_empty()
                    && pending[0].frame.external.is_empty();
                let used_inst_bytes = if pending.len() == 1 {
                    let f = &pending[0].frame;
                    if f.compact_glyphs.is_active() {
                        f.compact_glyphs.len() as u64
                            * std::mem::size_of::<instance::CompactGlyph>() as u64
                    } else {
                        f.instances.len() as u64 * std::mem::size_of::<instance::Instance>() as u64
                    }
                } else {
                    0
                };
                if can_inline && let Some(direct) = self.direct_uploads.as_mut() {
                    self.atlas.upload_committed_with_tail(
                        &self.device,
                        &self.queue,
                        writes,
                        Some((direct, used_inst_bytes)),
                    )
                } else {
                    self.atlas
                        .upload_committed_deferred(&self.device, &self.queue, writes)
                }
            }
            #[cfg(not(all(unix, not(target_vendor = "apple"))))]
            {
                self.atlas
                    .upload_committed_deferred(&self.device, &self.queue, writes)
            }
        };
    }

    /// `AtlasPlan::Resize`'s cold path: repacks surviving coverage into
    /// the target shape, remaps this batch's references to the new
    /// origins, and queues the copies ahead of the frame's uploads
    /// (#3302). `false` — every still-`Ok` result marked
    /// [`RenderError::AtlasExhausted`] — when even the surviving set
    /// does not fit; the repack issued no copy work then.
    fn repack_atlas(
        &mut self,
        size: u32,
        pages: u32,
        pending: &mut [Box<SurfaceState>],
        results: &mut [Result<Lowered, RenderError>],
    ) -> bool {
        if let Some(atlas_upload) = self.atlas.take_pending_upload() {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let _submit = self.submit_lock.lock().expect("submit guard");
            self.queue.submit([atlas_upload]);
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("atlas relocation"),
            });
        let Some(relocation) = self.atlas.relocate(&self.device, &mut encoder, size, pages) else {
            Self::discard_unapplied(pending, results);
            return false;
        };
        if !relocation.is_identity() {
            for (surf, result) in pending.iter_mut().zip(results.iter()) {
                let Ok(lowered) = result else {
                    continue;
                };
                Self::remap_surface(&relocation, surf, lowered);
            }
        }
        // An atlas that migrated no cells — the empty-atlas grow —
        // recorded no copies, so there is nothing to submit.
        if relocation.has_copies() {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let _submit = self.submit_lock.lock().expect("submit guard");
            self.queue.submit([encoder.finish()]);
            track_submission(&self.queue, &self.tracker);
            diag::submit(&self.device, &self.queue, "atlas relocation");
        }
        true
    }

    /// Re-points one surface's retained and frame UVs at the repack's
    /// new origins. Every live emission's sampled cells were pinned
    /// through `replay_pins` or the pending batch, so
    /// [`glyph::Relocation::cell`] never misses for them — a miss is an
    /// invariant violation. Emissions whose old references were already
    /// stale drop; the survivors' refs are rebuilt at apply from the
    /// remapped coordinates (#3302).
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "atlas UVs are nonnegative integer texel origins stored as f32 — exact both directions"
    )]
    fn remap_surface(relocation: &glyph::Relocation, surf: &mut SurfaceState, lowered: &Lowered) {
        if surf.frame.compact_glyphs.is_active() {
            surf.frame.materialize_compact_glyphs();
        }
        for content in surf.layers.values_mut() {
            if content.is_streaming() {
                continue;
            }
            let (_, emissions) = content.retained.prepared();
            for entry in emissions.iter_mut() {
                let Some(emission) = entry.data.as_ref() else {
                    continue;
                };
                if !content.storage.refs[emission.refs_range()]
                    .iter()
                    .all(|&(slot, epoch)| relocation.old_ref_live(slot, epoch))
                {
                    entry.data = None;
                }
            }
            // The dead ranges above are never read again — every
            // surviving emission's pairs are refolded at apply — so
            // the arena refills rather than accumulating stale pairs.
            content.storage.refs.clear();
            for entry in emissions.iter_mut() {
                let Some(emission) = entry.data.as_mut() else {
                    continue;
                };
                // Unplaced pending cells still hold `(0, 0)`: their
                // deferred patches name the new origins instead (#119).
                let pending = emission
                    .pending_cells()
                    .map(|i| (lowered.emission_patches[i].0 - emission.cell_inst_base()) as usize);
                let instances = emission.instances.clone();
                for inst in Self::placed(content.storage.instances[instances].iter_mut(), pending) {
                    if uses_atlas_cell(inst.kind(), inst.uv[0]) {
                        let loc = relocation
                            .cell(inst.uv[0] as u32, inst.uv[1] as u32)
                            .expect("a pinned emission's cells migrate with the repack");
                        inst.uv = [loc.x as f32, loc.y as f32];
                    }
                }
                emission.refs = lower::DEFERRED_REFS;
            }
        }
        let cell_pending = lowered.cell_patches.iter().map(|&(i, ..)| i as usize);
        for inst in Self::placed(surf.frame.instances.iter_mut(), cell_pending) {
            if uses_atlas_cell(inst.meta[0], inst.uv[0]) {
                let loc = relocation
                    .cell(inst.uv[0] as u32, inst.uv[1] as u32)
                    .expect("a pinned cell migrates with the repack");
                inst.uv[..2].copy_from_slice(&[loc.x as f32, loc.y as f32]);
            }
        }
        let mask_pending = lowered.mask_patches.iter().map(|&(i, _)| i as usize);
        for inst in Self::placed(surf.frame.instances.iter_mut(), mask_pending) {
            let flags = inst.meta[3] >> 24;
            if flags & instance::FLAG_HAS_MASK != 0 && flags & instance::FLAG_MASK_TEXTURE == 0 {
                let loc = relocation
                    .cell(inst.uv[2] as u32, inst.uv[3] as u32)
                    .expect("a pinned mask cell migrates with the repack");
                inst.uv[2..].copy_from_slice(&[loc.x as f32, loc.y as f32]);
            }
        }
    }

    /// The shelf slots the commit must pin: the shelves each new
    /// emission's glyph instances sample plus the clip masks bound
    /// through `uv[2..3]` — all recovered from stored UVs, so the
    /// lowering records no slot list (#119).
    fn replay_pins(
        &self,
        pending: &mut [Box<SurfaceState>],
        results: &[Result<Lowered, RenderError>],
        touches: &mut Vec<u32>,
    ) -> usize {
        for (surf, result) in pending.iter_mut().zip(results.iter()) {
            // A failed lowering leaves retained emissions whose
            // pending cells index a patch list that never applies —
            // the surface is discarded below, so none of its pins may
            // stand (#119).
            let Ok(lowered) = result else {
                continue;
            };
            for content in surf.layers.values_mut() {
                if content.is_streaming() {
                    continue;
                }
                let (_, emissions) = content.retained.prepared();
                for emission in emissions.iter().filter_map(|e| e.data.as_ref()) {
                    // An emission's pending cells carry no atlas
                    // origin until `apply_pending` places them — their
                    // stored UVs are still `(0, 0)`, so resolving one
                    // would pin whatever shelf covers the atlas
                    // origin. Their patch range names them already,
                    // ascending by instance (#2440).
                    let pending = emission.pending_cells().map(|i| {
                        (lowered.emission_patches[i].0 - emission.cell_inst_base()) as usize
                    });
                    Self::for_each_glyph_shelf(
                        &self.atlas,
                        Self::placed(
                            content.storage.instances[emission.instances.clone()].iter(),
                            pending,
                        ),
                        |slot| touches.push(slot),
                    );
                    // One stored UV names only the shelf its own quad
                    // samples, but an emission's band set is wider: a
                    // region interval widened across cells can span
                    // shelves. The `(slot, epoch)` refs folded at
                    // apply hold every band the emission samples, so
                    // the still-live ones pin too (#2909). A deferred
                    // `refs` has no pairs yet — apply derives them,
                    // and every cell they will name is already pinned
                    // by the UV scan above.
                    if emission.refs & lower::DEFERRED_REFS == 0 {
                        touches.extend(
                            content.storage.refs[emission.refs_range()]
                                .iter()
                                .filter(|&&(slot, epoch)| self.atlas.shelf_matches(slot, epoch))
                                .map(|&(slot, _)| slot),
                        );
                    }
                }
            }
            // Placed `KIND_GLYPH` / `KIND_REGION` frame instances whose
            // retained emission slot was later overwritten (across cells of a
            // multi-tile `Picture`) still sample their atlas cells during this
            // commit and are remapped by `remap_surface`. Only surfaces that
            // realized picture tiles this frame can have overwritten emissions,
            // so picture-free commits skip this extra frame-instance pass.
            if lowered.has_volatile_glyphs || lowered.realize.iter().any(|r| r.picture.is_some()) {
                let cell_pending = lowered.cell_patches.iter().map(|&(inst, ..)| inst as usize);
                let mut hint = None;
                if surf.frame.compact_glyphs.is_active() {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "atlas coordinates are <= 16384 and fit f32 exactly"
                    )]
                    for g in Self::placed(surf.frame.compact_glyphs.as_slice().iter(), cell_pending)
                    {
                        let x = (g.atlas_xy & 0xffff) as f32;
                        let y = (g.atlas_xy >> 16) as f32;
                        if let Some(slot) = self.atlas.shelf_at_hint(x, y, &mut hint) {
                            touches.push(slot);
                        }
                    }
                } else {
                    for inst in Self::placed(surf.frame.instances.iter(), cell_pending) {
                        if uses_atlas_cell(inst.meta[0], inst.uv[0])
                            && let Some(slot) =
                                self.atlas.shelf_at_hint(inst.uv[0], inst.uv[1], &mut hint)
                        {
                            touches.push(slot);
                        }
                    }
                }
            }
            // Clip masks bound through `uv[2..3]` pin the same way:
            // the frame's masked instances recover their shelf from
            // the stored atlas coordinates. A mask still pending its
            // placement keeps the unpatched `(0, 0)` there — the
            // lowering's `mask_patches` names those instances,
            // ascending by slot (#2440).
            let pending = lowered.mask_patches.iter().map(|&(inst, _)| inst as usize);
            for inst in Self::placed(surf.frame.instances.iter(), pending) {
                let flags = inst.meta[3] >> 24;
                if flags & instance::FLAG_HAS_MASK != 0
                    && flags & instance::FLAG_MASK_TEXTURE == 0
                    && let Some(slot) = self.atlas.shelf_at(inst.uv[2], inst.uv[3])
                {
                    touches.push(slot);
                }
            }
        }
        // Pins stay frame-scoped: only the shelves this frame's
        // emissions and masks sample are marked. Bands a retained
        // emission sampled in an earlier frame are deliberately left
        // unpinned: evicting them is what keeps the atlas bounded, and
        // the emission's stale check re-lowers it if it displays again
        // (#119).
        touches.len()
    }

    /// Drops the elements of `items` whose indices appear in
    /// `unplaced` — an ascending set of positions whose stored UVs
    /// still lack an atlas origin: pending cells and pending clip
    /// masks patch it in at apply, so resolving them pins the shelf
    /// covering `(0, 0)`, not one they sampled (#2440).
    fn placed<T>(
        items: impl Iterator<Item = T>,
        mut unplaced: impl Iterator<Item = usize>,
    ) -> impl Iterator<Item = T> {
        let mut next = unplaced.next();
        items.enumerate().filter_map(move |(i, item)| {
            if next == Some(i) {
                next = unplaced.next();
                None
            } else {
                Some(item)
            }
        })
    }

    /// The shelves `instances`' glyph quads sample, recovered from their
    /// stored UVs — the leaf records no per-cell slot at emit time, so
    /// the commit derives them here instead (#119).
    fn for_each_glyph_shelf<'a>(
        atlas: &Atlas,
        instances: impl Iterator<Item = &'a lower::RetainedInstance>,
        mut f: impl FnMut(u32),
    ) {
        let mut hint = None;
        for inst in instances {
            if uses_atlas_cell(inst.kind(), inst.uv[0])
                && let Some(slot) = atlas.shelf_at_hint(inst.uv[0], inst.uv[1], &mut hint)
            {
                f(slot);
            }
        }
    }

    /// Drops one surface's retained emissions: unapplied pending cells
    /// index a raster list that never landed, so nothing they recorded
    /// may hit next frame (#119).
    fn discard_surface(surf: &mut SurfaceState) {
        for content in surf.layers.values_mut() {
            content.invalidate();
        }
    }

    /// [`Self::discard_surface`] for every surface at `from` onward and
    /// marks the still-`Ok` results [`RenderError::AtlasExhausted`]
    /// (#119).
    fn discard_unapplied(
        pending: &mut [Box<SurfaceState>],
        results: &mut [Result<Lowered, RenderError>],
    ) {
        for (surf, result) in pending.iter_mut().zip(results.iter_mut()) {
            Self::discard_surface(surf);
            if result.is_ok() {
                *result = Err(RenderError::AtlasExhausted);
            }
        }
    }

    #[inline]
    #[expect(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "single-site atlas patch commit and atlas coordinates fit exactly in f32"
    )]
    fn apply_pending(
        &mut self,
        surf: &mut SurfaceState,
        lowered: &mut Lowered,
        writes: &mut glyph::CellWrites,
    ) -> Result<(), RenderError> {
        let pending = std::mem::take(&mut lowered.pending);
        let mut origins = std::mem::take(&mut self.pending_origins);
        origins.clear();
        let paths: Vec<_> = if pending.is_empty() {
            lowered.path_arena.clear();
            Vec::new()
        } else {
            // The batch's texel arena moves into the commit's writes, which
            // keep it alive until the upload below has consumed its bytes.
            let arena = writes.push_arena(std::mem::take(&mut lowered.path_arena));
            let mut has_paths = false;
            let mut has_gpu = false;
            for raster in pending {
                let origin = self.apply_raster(raster, arena, writes)?;
                match origin {
                    PendingOrigin::Path(_) => has_paths = true,
                    PendingOrigin::Gpu(_) => has_gpu = true,
                    PendingOrigin::Glyph(..) | PendingOrigin::Mask(_) | PendingOrigin::None => {}
                }
                origins.push(origin);
            }
            // DrawRange.gpu records a pending index; resolve it to the
            // compute record `apply_raster` assigned (issue #2543).
            if has_gpu {
                for range in surf
                    .frame
                    .passes
                    .iter_mut()
                    .flat_map(|pass| pass.ranges.iter_mut())
                {
                    if let Some(p) = range.gpu {
                        let PendingOrigin::Gpu(index) = origins[p as usize] else {
                            unreachable!("gpu draw range must reference a GpuPath raster");
                        };
                        range.gpu = Some(index);
                    }
                }
            }
            // Admissions can move the atlas's map entries. Borrow only after
            // the whole batch is placed; its touched shelves remain pinned.
            if has_paths {
                origins
                    .iter()
                    .map(|origin| match origin {
                        PendingOrigin::Path(key) => {
                            Some(self.atlas.path(*key).expect("just stored"))
                        }
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };
        let cell_origin = |p: u32, c: u32| match &origins[p as usize] {
            PendingOrigin::Glyph((x, y), _) => [*x as f32, *y as f32],
            PendingOrigin::Path(_) => {
                let cell = &paths[p as usize].expect("admitted path").cells[c as usize];
                [f32::from(cell.x), f32::from(cell.y)]
            }
            _ => unreachable!("cell patch must reference cell raster"),
        };
        for content in surf.layers.values_mut() {
            if content.is_streaming() {
                continue;
            }
            let (_, emissions) = content.retained.prepared();
            for emission in emissions.iter_mut().filter_map(|e| e.data.as_mut()) {
                // The emission's atlas references are the shelves it
                // touched while lowering plus the bands its deferred
                // rasters resolved to — recorded as `(slot, band epoch)`
                // pairs contiguous at the storage tail. Duplicates are
                // harmless (epoch checks are idempotent and pin marks
                // dedupe themselves), so the fold writes directly — no
                // per-emission set allocation (#119).
                // Deferred `refs` resolve here: the frame's touched
                // slots and each placed cell's bands join as one
                // contiguous `(slot, epoch)` extent at the storage
                // tail (#119).
                if emission.refs & lower::DEFERRED_REFS != 0 || !emission.pending_cells_empty() {
                    let first = content.storage.refs.len();
                    let mut previous_pending = None;
                    for i in emission.pending_cells() {
                        let (inst, p, c) = lowered.emission_patches[i];
                        let local = inst - emission.cell_inst_base();
                        content.storage.instances[emission.instances.start + local as usize].uv
                            [..2]
                            .copy_from_slice(&cell_origin(p, c));
                        // Path cell patches are consecutive. Register their
                        // complete shelf set once instead of once per cell.
                        if previous_pending != Some(p) {
                            let bands = match &origins[p as usize] {
                                PendingOrigin::Glyph(_, slot) => slot.as_slice(),
                                PendingOrigin::Path(_) => self.atlas.emit_slot_arena(
                                    paths[p as usize].expect("admitted path").slots.clone(),
                                ),
                                _ => unreachable!("cell patch must reference cell raster"),
                            };
                            content.storage.refs.extend(
                                bands
                                    .iter()
                                    .map(|&slot| (slot, self.atlas.shelf_epoch(slot))),
                            );
                        }
                        previous_pending = Some(p);
                    }
                    // Glyph cells record no slot at emit time: the shelf
                    // each stored UV samples is recovered here instead
                    // (#119).
                    Self::for_each_glyph_shelf(
                        &self.atlas,
                        content.storage.instances[emission.instances.clone()].iter(),
                        |slot| {
                            content
                                .storage
                                .refs
                                .push((slot, self.atlas.shelf_epoch(slot)));
                        },
                    );
                    emission.clear_pending_cells();
                    emission.refs =
                        lower::Emission::pack_refs(first, content.storage.refs.len() - first);
                }
                // Restamp only when every reference survived this
                // commit's evictions; a stale emission must keep an
                // older stamp so its next hit check walks the refs
                // and re-lowers (#119).
                let live = content.storage.refs[emission.refs_range()]
                    .iter()
                    .all(|&(s, ep)| self.atlas.shelf_matches(s, ep));
                if live {
                    emission.live_stamp = self.atlas.live_stamp();
                }
            }
        }
        if surf.frame.compact_glyphs.is_active() {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "atlas texel origins are nonnegative integers within u16"
            )]
            for (inst, p, c) in lowered.cell_patches.drain(..) {
                let [x, y] = cell_origin(p, c);
                surf.frame
                    .compact_glyphs
                    .patch_xy(inst as usize, x as u16, y as u16);
            }
        } else {
            for (inst, p, c) in lowered.cell_patches.drain(..) {
                let [x, y] = cell_origin(p, c);
                surf.frame.instances.patch_uv_xy(inst as usize, x, y);
            }
        }
        for (inst, p) in lowered.mask_patches.drain(..) {
            let PendingOrigin::Mask(origin) = &origins[p as usize] else {
                unreachable!("mask patch must reference mask raster");
            };
            surf.frame.instances.patch_uv_zw(inst as usize, *origin);
        }
        self.pending_origins = origins;
        Ok(())
    }

    fn apply_raster(
        &mut self,
        raster: PendingRaster,
        arena: u32,
        writes: &mut glyph::CellWrites,
    ) -> Result<PendingOrigin, RenderError> {
        match raster {
            PendingRaster::Glyph {
                key,
                left,
                top,
                w,
                h,
                texels,
            } => {
                let hit = self.atlas.get(&key).is_some();
                // An outline-less glyph owns no cell, so its admission
                // references no band (#2327).
                let out = self
                    .atlas
                    .place_glyph(key, left, top, w, h, texels, writes)
                    .map(|(origin, shelf)| PendingOrigin::Glyph(origin, shelf))
                    .ok_or(RenderError::AtlasFull)?;
                if !hit && w == 0 {
                    diag::atlas_cell(&self.device, (0, 0, 0, 0));
                }
                Ok(out)
            }
            PendingRaster::GlyphOutline { key, outline } => {
                self.atlas.cache_outline(key, outline);
                Ok(PendingOrigin::None)
            }
            PendingRaster::Path { key, emit, cells } => {
                self.atlas
                    .place_path(key, emit, cells, arena, writes)
                    .ok_or(RenderError::AtlasFull)?;
                Ok(PendingOrigin::Path(key))
            }
            PendingRaster::Mask {
                key,
                mask,
                w,
                h,
                texels,
            } => {
                self.atlas
                    .place_mask(key, mask, w, h, texels, writes)
                    .ok_or(RenderError::AtlasFull)?;
                Ok(PendingOrigin::Mask(
                    self.atlas.mask_origin(key).expect("just stored"),
                ))
            }
            PendingRaster::ShadowMask { key, w, h, texels } => self
                .atlas
                .place_shadow_mask(key, w, h, texels, writes)
                .map(|(origin, shelf)| PendingOrigin::Glyph(origin, shelf))
                .ok_or(RenderError::AtlasFull),
            PendingRaster::MaskTexture {
                key,
                mask,
                w,
                h,
                texels,
            } => {
                self.atlas
                    .store_mask_texture(&self.device, &self.queue, key, mask, w, h, &texels);
                Ok(PendingOrigin::None)
            }
            PendingRaster::Colr { font, key, picture } => {
                if let Some(font) = self.fonts.get_mut(&font) {
                    font.colr.borrow_mut().entry(key).or_insert(picture);
                }
                Ok(PendingOrigin::None)
            }
            PendingRaster::Bitmap {
                key,
                em,
                width,
                height,
                upload,
            } => {
                if !self.bitmaps.contains_key(&key) {
                    let image = create_gpu_image(
                        &self.device,
                        &self.queue,
                        "bitmap glyph",
                        (width, height),
                        &upload,
                    );
                    self.bitmaps.insert(key, GpuBitmap { image, em });
                }
                Ok(PendingOrigin::None)
            }
            PendingRaster::GpuPath { draw, retain } => {
                let index = self.gpu_cov.draw(&draw, retain)?;
                Ok(PendingOrigin::Gpu(index))
            }
        }
    }

    #[cfg_attr(
        not(all(unix, not(target_vendor = "apple"))),
        expect(clippy::unused_self, reason = "only Vulkan checks self.tile_mirror")
    )]
    const fn local_read_targets(&self) -> bool {
        #[cfg(all(unix, not(target_vendor = "apple")))]
        {
            self.tile_mirror.is_eligible()
        }
        #[cfg(not(all(unix, not(target_vendor = "apple"))))]
        {
            false
        }
    }

    /// What this engine's tile executor can hold, or why there is none
    /// to plan for (issues #2549, #2191).
    ///
    /// Both executors bind four slots — slot zero stores the epoch's
    /// output, the other three carry live intermediates — in
    /// `Rgba16Float`, and both order a slot's accesses per pixel within
    /// a pass, so a frame whose isolation scratches are stored in
    /// another format can never place one on chip and is not planned at
    /// all. An `Rgba32Float` surface is planned: the planner keeps its
    /// parts out of every epoch for [`composition::Materialization::Format`]. What differs is what makes the executor available:
    ///
    /// - Apple's shaders come from the prebuilt metallib (#57), so a
    ///   build that delivers WGSL has no executor to plan for.
    /// - Vulkan's need the device to have been opened with local read
    ///   (per-pixel attachment access or by-region barriers, #2570) and to
    ///   have lazily allocated memory for the slots;
    ///   [`GpuRenderer::tile_mirror`] holds the mirror exactly when both
    ///   hold, and otherwise the capability that is missing.
    ///
    /// The error is the reason the frame's images are attributed to, so
    /// a census distinguishes "this build has no executor" from "this
    /// device cannot run one".
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_self,
            reason = "tile executor state exists only on Unix"
        )
    )]
    fn tile_limits(&self) -> Result<composite::plan::Limits, composition::Materialization> {
        // Which executor this target has, and whether it is installed.
        // The mirror is absent only because the Vulkan device declined,
        // so the capability it lacks is the reason; a non-metallib
        // Apple build and a target with no executor at all share
        // `NoExecutor`.
        #[cfg(target_vendor = "apple")]
        let (slots, ordering) = (
            composite::metal::SLOTS,
            (self.shader_delivery == shaders::ShaderDelivery::Metallib)
                .then_some(composite::plan::Ordering::PerPixel)
                .ok_or(composition::Materialization::NoExecutor),
        );
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let (slots, ordering) = (
            composite::vulkan::SLOTS,
            self.tile_mirror
                .ordering()
                .map_err(|declined| match declined {
                    composite::vulkan::Declined::Access(_) => {
                        composition::Materialization::DeviceAccess
                    }
                    composite::vulkan::Declined::TransientMemory => {
                        composition::Materialization::TransientMemory
                    }
                }),
        );
        #[cfg(not(unix))]
        let (slots, ordering) = (0, Err(composition::Materialization::NoExecutor));

        Ok(composite::plan::Limits {
            slots,
            format: WORKING_FORMAT,
            ordering: ordering?,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one surface's frame application and buffer growth"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "filters are passed separately from GpuCore to keep GpuCore: Send"
    )]
    fn lower_surface(
        &mut self,
        filters: &filter::Registry,
        id: SurfaceId,
        stats: &mut FrameStats,
        inst_base: u32,
        stop_base: u32,
        globals_base: u32,
        lowered: Result<Lowered, RenderError>,
    ) -> Result<(), RenderError> {
        diag::set_surface(Some(id.raw()));
        let Lowered {
            glyphs,
            paths,
            commands,
            layers,
            realize,
            composed,
            ..
        } = lowered?;
        stats.commands_lowered += commands;
        stats.layers_composed += layers;
        stats.glyphs_rasterized += glyphs;
        stats.paths_rasterized += paths;
        stats.projective_realized += u32::try_from(
            realize
                .iter()
                .filter(|image| image.key.picture.is_none())
                .count(),
        )
        .unwrap_or(u32::MAX);
        stats.projective_composed +=
            u32::try_from(composed.iter().filter(|key| key.picture.is_none()).count())
                .unwrap_or(u32::MAX);
        stats.picture_tiles_invalidated += u32::try_from(
            realize
                .iter()
                .filter(|image| image.key.picture.is_some())
                .count(),
        )
        .expect("frame tile count fits u32");
        stats.picture_tiles_composed +=
            u32::try_from(composed.iter().filter(|key| key.picture.is_some()).count())
                .expect("frame tile count fits u32");
        self.allocate_projective(filters, id, realize, composed)?;
        // What the backend's tile executor can hold, read before the
        // surface is borrowed for the frame's attachment planning.
        let tile_limits = self.tile_limits();
        // Apply this surface's frame and plan materialized image storage.
        let local_read = self.local_read_targets();
        let Some(surf) = self.surfaces.get_mut(&id) else {
            return Ok(());
        };
        surf.frame.resolve_filter_outputs(filters)?;
        for (&layer, entry) in &mut surf.static_layers {
            if !surf.plan.planes.iter().any(|plane| plane.layer == layer) {
                entry.capture = None;
                continue;
            }
            if entry.capture.is_none() {
                surf.command_damage.forget();
                let domain = entry.domain.expect("a static candidate has a domain");
                let (texture, view) = create_target(
                    &self.device,
                    "static plane capture",
                    domain.size,
                    TARGET_USAGES,
                    surf.format,
                );
                entry.capture = Some(planes::static_layer::Capture {
                    domain,
                    source: Some((texture, view)),
                    generation: self.frame_count,
                    dirty: true,
                });
            }
        }
        // One engine texture per part above the first, as the plan split
        // the surface.
        let parts = surf.plan.parts() - 1;
        let part_bytes = u64::from(surf.size.0) * u64::from(surf.size.1) * texel_bytes(surf.format);
        while surf.parts.len() < parts {
            surf.parts.push(create_tile_target(
                &self.device,
                &self.adapter,
                local_read,
                "engine part",
                surf.size,
                TARGET_USAGES,
                surf.format,
            ));
            diag::create(&self.device, "engine part", part_bytes);
        }
        if surf.parts.len() > parts {
            diag::retire(
                &self.device,
                diag::RetireArgs {
                    label: "engine part",
                    class: diag::Class::Target,
                    bytes: part_bytes * (surf.parts.len() - parts) as u64,
                    used_in_latest_submit: true,
                    reason: "plan",
                },
            );
            // A cached direct-resolve bind on a retired part would keep
            // its texture alive past the retire above.
            for (_, view) in surf.parts.split_off(parts) {
                surf.drop_resolve_binds_on(&self.device, &view, "backdrop resolve");
            }
        }
        // Damage dependencies exist on every backend; tile limits only
        // determine whether those images can stay in a native epoch.
        surf.composition_cache.update(
            &mut surf.composition,
            &surf.frame,
            composite::plan::Formats {
                content: self.config.scratch_format == ScratchFormat::Content,
                surface: surf.format,
                scratch: self.scratch_format,
            },
            tile_limits,
        );
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        surf.command_damage
            .update_resources_parallel(&surf.frame, &self.preparation, |range| {
                match &range.image {
                    Some(lower::ImageSource::Content(id)) => self
                        .producers
                        .get(id)
                        .and_then(gpu_content::Producer::current)
                        .map_or(0, |slot| slot.generation),
                    Some(lower::ImageSource::Registered(id)) => self.images[id].revision,
                    _ => 0,
                }
            });
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        surf.command_damage
            .update_resources(&surf.frame, |range| match &range.image {
                Some(lower::ImageSource::Content(id)) => self
                    .producers
                    .get(id)
                    .and_then(gpu_content::Producer::current)
                    .map_or(0, |slot| slot.generation),
                Some(lower::ImageSource::Registered(id)) => self.images[id].revision,
                _ => 0,
            });
        for (index, key) in &surf.frame.filters {
            if filters.wants_redraw(*key) {
                surf.command_damage.invalidate_pass(&surf.frame, *index);
            }
        }
        if self.shaders.has_registrations() {
            for (index, pass) in surf.frame.passes.iter().enumerate() {
                for range in &pass.ranges {
                    if let Some(lower::ImageSource::Shader(key)) = &range.image
                        && self.shaders.is_time_dependent(key)
                    {
                        surf.command_damage
                            .invalidate_range(&surf.frame, index, range);
                    }
                }
            }
        }
        let single_full_clear = surf.frame.passes.len() == 1
            && surf.frame.passes[0].target == Target::Part(0)
            && surf.frame.passes[0].clear.is_some()
            && surf.frame.passes[0].capture.is_none()
            && surf.frame.passes[0].backdrop_copy.is_none()
            && surf.frame.filters.is_empty()
            && surf.frame.shadows.is_empty()
            && surf.frame.reduces.is_empty()
            && surf.composition.epochs().next().is_none()
            && surf.command_damage.pass_is_full(0);
        if single_full_clear {
            let region = surf.frame.passes[0].region;
            surf.draw_demand.set_single_full(region);
            stats.surface_pixels += u64::from(surf.size.0) * u64::from(surf.size.1);
            stats.damaged_surface_pixels += u64::from(region[2]) * u64::from(region[3]);
            surf.repaint_clears.clear_single();
        } else {
            surf.propagated_damage
                .update(&surf.frame, &surf.composition, |index, region| {
                    for rect in surf.command_damage.pass(index).rectangles() {
                        damage::add(region, rect.xywh().into());
                    }
                });
            tracing::trace!(
                command_invalidated_pass_pixels = surf.command_damage.pixels(),
                "command damage before effect propagation"
            );
            surf.draw_demand.update(
                &surf.frame,
                &surf.composition,
                |index, target, pass_region, required| {
                    let changed = surf.propagated_damage.pass(index);
                    if changed.is_empty() {
                        return;
                    }
                    let clears_target = surf
                        .frame
                        .passes
                        .iter()
                        .find(|pass| pass.target == target)
                        .is_some_and(|pass| pass.clear.is_some());
                    let area = u64::from(pass_region[2]) * u64::from(pass_region[3]);
                    // Partial clear runs a load+store pass plus `N` scissored
                    // replays of the scene's geometry, whereas hardware
                    // LoadOp::Clear writes the target once with no attachment load.
                    // Past 1/4 of the target, or when fragmented across 4+ rects
                    // covering at least 1/16 of the target, full clear wins.
                    let pixel_area = changed.pixel_area();
                    if clears_target
                        && (pixel_area.saturating_mul(4) >= area
                            || (changed.rectangles().len() >= 4
                                && pixel_area.saturating_mul(16) >= area))
                    {
                        damage::add(required, pass_region);
                    } else {
                        for rect in changed.rectangles() {
                            damage::add(required, rect.xywh().into());
                        }
                    }
                },
            );
            stats.surface_pixels += u64::from(surf.size.0) * u64::from(surf.size.1);
            stats.damaged_surface_pixels += surf.draw_demand.surface_pixels(&surf.frame, surf.size);
            if surf.frame.compact_glyphs.is_active() {
                surf.materialize_compact_for_partial_clear();
            }
            surf.repaint_clears
                .prepare(&mut surf.frame, &surf.draw_demand);
        }
        if !surf.composition.scratch.is_empty() || !surf.scratch.is_empty() {
            let region_max: Vec<_> = surf
                .composition
                .scratch
                .iter()
                .map(|slot| (slot.size, slot.format))
                .collect();
            // Reuse storage within a format; a format change replaces the texture.
            let mut retired_slots = Vec::new();
            surf.scratch.retain(|slot, texture| {
                let keep = region_max
                    .get(*slot)
                    .is_some_and(|(size, _)| *size != (0, 0));
                if !keep {
                    diag::retire(
                        &self.device,
                        diag::RetireArgs {
                            label: "isolation scratch",
                            class: diag::Class::Target,
                            bytes: u64::from(texture.width)
                                * u64::from(texture.height)
                                * texel_bytes(texture.texture.format()),
                            used_in_latest_submit: true,
                            reason: "tile lifetime",
                        },
                    );
                    retired_slots.push(*slot);
                }
                keep
            });
            if !retired_slots.is_empty() {
                surf.bind_gen += 1;
                retire_binds1(
                    surf,
                    &self.device,
                    self.images_gen,
                    self.atlas.mask_texture_generation(),
                    "tile lifetime",
                    |key| matches!(key.0, Some(Source::Scratch(i)) if retired_slots.contains(&i)),
                );
            }
            for (i, &((w, h), format)) in region_max.iter().enumerate() {
                if w == 0 || h == 0 {
                    continue;
                }
                let (nw, nh) = (
                    w.max(
                        surf.scratch
                            .get(&i)
                            .filter(|s| s.texture.format() == format)
                            .map_or(0, |s| s.width),
                    ),
                    h.max(
                        surf.scratch
                            .get(&i)
                            .filter(|s| s.texture.format() == format)
                            .map_or(0, |s| s.height),
                    ),
                );
                if surf
                    .scratch
                    .get(&i)
                    .is_some_and(|s| s.width >= w && s.height >= h && s.texture.format() == format)
                {
                    continue;
                }
                if nw > self.device.limits().max_texture_dimension_2d
                    || nh > self.device.limits().max_texture_dimension_2d
                {
                    return Err(RenderError::Render(
                        "isolation capture exceeds device texture extent".into(),
                    ));
                }
                let old_scratch = surf.scratch.get(&i).map_or(0, |s| {
                    u64::from(s.width) * u64::from(s.height) * texel_bytes(s.texture.format())
                });
                let (texture, view) = create_tile_target(
                    &self.device,
                    &self.adapter,
                    local_read,
                    "isolation scratch",
                    (nw, nh),
                    TARGET_USAGES,
                    format,
                );
                let target = ScratchTarget {
                    texture,
                    view,
                    width: nw,
                    height: nh,
                };
                diag::grow(
                    &self.device,
                    "isolation scratch",
                    diag::Class::Target,
                    old_scratch,
                    u64::from(nw) * u64::from(nh) * texel_bytes(format),
                    0,
                    true,
                );
                let replaced_view = surf.scratch.get(&i).map(|s| s.view.clone());
                surf.scratch.insert(i, target);
                surf.bind_gen += 1;
                // #169 A4: unsubmitted group-1 bind groups referencing the
                // replaced view keep its predecessor alive — drop them now.
                retire_binds1(
                    surf,
                    &self.device,
                    self.images_gen,
                    self.atlas.mask_texture_generation(),
                    "scratch regen",
                    |key| key.0 == Some(Source::Scratch(i)),
                );
                // A cached direct-resolve bind holds its source view the
                // same way: drop every group's entry that reads the
                // replaced scratch's view so its texture frees with it.
                if let Some(replaced_view) = replaced_view {
                    surf.drop_resolve_binds_on(&self.device, &replaced_view, "backdrop resolve");
                }
            }
        }
        // Backdrop-group captures are exactly their pass's region, in the
        // format of the target the capture copies from, and sampled by
        // later passes. The shared staging needs one allocation per
        // format, so the loop also accumulates the largest staged
        // device rect of each.
        let mut staged_max = [None; RENDER_FORMATS.len()];
        for (index, pass) in surf.frame.passes.iter().enumerate() {
            let Some(capture) = pass.capture else {
                continue;
            };
            let (w, h) = (pass.region[2], pass.region[3]);
            let format = stored_format(capture.copy_from, surf, index)?;
            let Some(group_state) = surf.backdrop_groups.get_mut(&capture.group) else {
                return Err(RenderError::Render(format!(
                    "backdrop group {} was not registered",
                    capture.group
                )));
            };
            let r = capture.region as usize;
            // #169 A4: like scratch, a capture is never shrunk or
            // regrown around an animated region size — it grows only
            // when the frame needs more, and `trim` releases it outside
            // the hot path.
            // A levelled group captures into a mipmapped texture whose
            // level-0 size is the region aligned up to the deepest
            // level's grid; the tail past the spec extent is never
            // written or read.
            let levels = group_state.spec.levels().get();
            let grid = 1 << (levels - 1);
            let (nw, nh) = (
                w.max(group_state.captures.get(r).map_or(0, |c| c.target.width))
                    .next_multiple_of(grid),
                h.max(group_state.captures.get(r).map_or(0, |c| c.target.height))
                    .next_multiple_of(grid),
            );
            if group_state.captures.get(r).is_none_or(|c| {
                c.target.width < nw || c.target.height < nh || c.target.texture.format() != format
            }) {
                let old_capture = group_state
                    .captures
                    .get(r)
                    .map_or(0, |c| target_bytes(&c.target, levels - 1));
                let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("backdrop capture"),
                    size: wgpu::Extent3d {
                        width: nw,
                        height: nh,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: levels,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: TARGET_USAGES | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor {
                    mip_level_count: Some(1),
                    ..wgpu::TextureViewDescriptor::default()
                });
                let source = (levels > 1)
                    .then(|| texture.create_view(&wgpu::TextureViewDescriptor::default()));
                let levels_views: Vec<wgpu::TextureView> = (1..levels)
                    .map(|level| {
                        texture.create_view(&wgpu::TextureViewDescriptor {
                            base_mip_level: level,
                            mip_level_count: Some(1),
                            ..wgpu::TextureViewDescriptor::default()
                        })
                    })
                    .collect();
                let target = Capture {
                    target: ScratchTarget {
                        view,
                        texture,
                        width: nw,
                        height: nh,
                    },
                    source,
                    levels: levels_views,
                    reduces: (1..levels).map(|_| None).collect(),
                };
                let new = target_bytes(&target.target, levels - 1);
                if r < group_state.captures.len() {
                    group_state.captures[r] = target;
                } else {
                    group_state.captures.resize_with(r, || Capture {
                        target: ScratchTarget {
                            texture: surf.target.clone(),
                            view: surf.view.clone(),
                            width: 0,
                            height: 0,
                        },
                        source: None,
                        levels: Vec::new(),
                        reduces: Vec::new(),
                    });
                    group_state.captures.push(target);
                }
                diag::grow(
                    &self.device,
                    "backdrop capture",
                    diag::Class::Target,
                    old_capture,
                    new,
                    0,
                    true,
                );
                surf.bind_gen += 1;
                // #169 A4: unsubmitted group-1 bind groups referencing
                // the replaced view keep its predecessor alive — drop
                // them now.
                let before = surf.binds1.len();
                surf.binds1
                    .retain(|key, _| {
                        !matches!(key.0, Some(Source::Backdrop { group, .. }) if group == capture.group)
                    });
                let dropped = before - surf.binds1.len();
                if dropped > 0 {
                    diag::bind_groups_dropped(&self.device, dropped as u64, "capture regen");
                }
                surf.binds1_stamp = (
                    surf.bind_gen,
                    self.images_gen,
                    self.atlas.mask_texture_generation(),
                );
            }
            if let Some(resolve) = resolve::of(pass).filter(|_| resolve::staged(pass)) {
                let entry = staged_max[format_slot(format)].get_or_insert((format, 0, 0));
                entry.1 = entry.1.max(resolve.device[2]);
                entry.2 = entry.2.max(resolve.device[3]);
            }
        }
        // A staged resolve's 1:1 device copy, one per format, shared by
        // every staged resolve on the surface and grown like a capture:
        // allocated once for the frame's largest staged device rect.
        for (i, entry) in staged_max.into_iter().enumerate() {
            let Some((format, dw, dh)) = entry else {
                continue;
            };
            let slot = &mut surf.staging[i];
            if slot
                .as_ref()
                .is_none_or(|c| c.width < dw || c.height < dh || c.texture.format() != format)
            {
                let (old, nw, nh) = slot.as_ref().map_or((0, dw, dh), |c| {
                    (c.bytes(), dw.max(c.width), dh.max(c.height))
                });
                let (texture, view) = create_target(
                    &self.device,
                    "backdrop staging",
                    (nw, nh),
                    TARGET_USAGES,
                    format,
                );
                let target = ScratchTarget {
                    texture,
                    view,
                    width: nw,
                    height: nh,
                };
                let new = target.bytes();
                *slot = Some(target);
                // The slot's staged-resolve bind reads the replaced view:
                // drop it with the texture so the predecessor is freed.
                surf.staging_bind[i] = None;
                diag::grow(
                    &self.device,
                    "backdrop staging",
                    diag::Class::Target,
                    old,
                    new,
                    0,
                    true,
                );
            }
        }
        // Regions dropped between frames drop their textures too.
        if !surf.backdrop_groups.is_empty() {
            let needed: FxHashMap<u64, u32> = surf
                .frame
                .passes
                .iter()
                .filter_map(|p| p.capture.map(|c| (c.group, c.region + 1)))
                .fold(FxHashMap::default(), |mut m, (g, n)| {
                    m.entry(g).and_modify(|e| *e = (*e).max(n)).or_insert(n);
                    m
                });
            for (gid, n) in needed {
                if let Some(state) = surf.backdrop_groups.get_mut(&gid)
                    && state.captures.len() > n as usize
                {
                    state.truncate(n as usize);
                    surf.bind_gen += 1;
                    let before = surf.binds1.len();
                    surf.binds1.retain(
                        |key, _| !matches!(key.0, Some(Source::Backdrop { group, .. }) if group == gid),
                    );
                    let dropped = before - surf.binds1.len();
                    if dropped > 0 {
                        diag::bind_groups_dropped(&self.device, dropped as u64, "capture trim");
                    }
                    surf.binds1_stamp = (
                        surf.bind_gen,
                        self.images_gen,
                        self.atlas.mask_texture_generation(),
                    );
                }
            }
        }
        // Backdrop textures for blend composites, sized like the scratch
        // pool to the largest region copied this frame.
        let mut backdrop_max = [(0u32, 0u32); RENDER_FORMATS.len()];
        let passes = surf
            .frame
            .passes
            .iter()
            .enumerate()
            .filter_map(|(index, pass)| {
                (!surf.composition.contains_native_pass(index)).then_some((index, pass))
            });
        for (index, pass) in passes {
            if let Some(r) = pass.backdrop_copy {
                let slot = blend_backdrop_slot(pass.target, surf, index)?;
                backdrop_max[slot].0 = backdrop_max[slot].0.max(r[2]);
                backdrop_max[slot].1 = backdrop_max[slot].1.max(r[3]);
            }
        }
        for (slot, &(w, h)) in backdrop_max.iter().enumerate() {
            if w == 0 || h == 0 {
                continue;
            }
            if surf.backdrop[slot]
                .as_ref()
                .is_some_and(|b| b.width >= w && b.height >= h)
            {
                continue;
            }
            let (nw, nh) = (
                w.max(surf.backdrop[slot].as_ref().map_or(0, |b| b.width)),
                h.max(surf.backdrop[slot].as_ref().map_or(0, |b| b.height)),
            );
            let format = RENDER_FORMATS[slot];
            let old_backdrop = surf.backdrop[slot].as_ref().map_or(0, |b| {
                u64::from(b.width) * u64::from(b.height) * texel_bytes(b.texture.format())
            });
            let (texture, view) = create_target(
                &self.device,
                "blend backdrop",
                (nw, nh),
                TARGET_USAGES | wgpu::TextureUsages::COPY_DST,
                format,
            );
            surf.backdrop[slot] = Some(ScratchTarget {
                texture,
                view,
                width: nw,
                height: nh,
            });
            surf.backdrop_cleared[slot] = None;
            diag::grow(
                &self.device,
                "blend backdrop",
                diag::Class::Target,
                old_backdrop,
                u64::from(nw) * u64::from(nh) * texel_bytes(format),
                0,
                true,
            );
            surf.bind_gen += 1;
            retire_binds1(
                surf,
                &self.device,
                self.images_gen,
                self.atlas.mask_texture_generation(),
                "backdrop regen",
                |key| key.1 == Some(slot),
            );
        }
        // Safety net: ensure compact-glyph mode only survives for a single
        // unpromoted full-clear linear solid-glyph pass at offset 0.
        if surf.frame.compact_glyphs.is_active()
            && (stop_base != 0
                || inst_base != 0
                || surf.promotes
                || surf.format == wgpu::TextureFormat::Rgba32Float
                || surf.frame.passes.len() != 1
                || !surf.frame.filters.is_empty()
                || !surf.frame.shadows.is_empty()
                || !surf.frame.reduces.is_empty()
                || !surf.frame.mips.is_empty()
                || !surf.frame.external.is_empty()
                || !surf.composed.is_empty()
                || !surf.realized.is_empty()
                || surf.composition.epochs().next().is_some()
                || surf.frame.passes[0].target != lower::Target::Part(0)
                || surf.frame.passes[0].clear.is_none()
                || surf.frame.passes[0].space != cherenkov::BlendSpace::Linear
                || coverage_order(&surf.frame.passes[0])
                || surf.frame.passes[0].capture.is_some()
                || surf.frame.passes[0].backdrop_copy.is_some()
                || resolve::of(&surf.frame.passes[0]).is_some()
                || surf.repaint_clears.instance(0).is_some()
                || self.gpu_cov.has_draws())
        {
            surf.frame.materialize_compact_glyphs();
        }
        // Gradient, clip, grad-param, and union instances index stops
        // absolutely; shift every live stop index by this surface's stop base.
        if stop_base != 0 {
            for inst in &mut surf.frame.instances {
                // Inline-affine projective instances pack their rows into the
                // instance fields and reference no stop records.
                if inst.meta[1] == instance::PAINT_PROJECTIVE && inst.meta[2] == u32::MAX {
                    continue;
                }
                let kind = inst.meta[0];
                if kind != instance::KIND_POLYGON && kind != instance::KIND_REGION {
                    inst.meta[2] += stop_base;
                }
                let flags = inst.meta[3] >> 24;
                if flags & (instance::FLAG_HAS_CLIP | instance::FLAG_HAS_MASK) != 0 {
                    inst.set_clip_stop(inst.clip_stop() + stop_base);
                }
                if instance::has_grad_stop(inst.meta[1]) {
                    inst.set_grad_stop(inst.grad_stop() + stop_base);
                }
                // A union member's `uv[0]` bitcast holds its record run's
                // base `Stop` index inside the surface's stops section;
                // shift it into the shared frame buffer's coordinates.
                if flags & instance::FLAG_UNION != 0 {
                    inst.uv[0] = f32::from_bits(inst.uv[0].to_bits() + stop_base);
                }
            }
        }
        if self.gpu_cov.has_draws() {
            let mut gpu_draws = std::mem::take(&mut self.gpu_draw_ranges);
            gpu_draws.clear();
            gpu_draws.extend(
                surf.frame
                    .passes
                    .iter()
                    .flat_map(|pass| &pass.ranges)
                    .filter_map(|range| range.gpu.map(|index| (index, range.instances.start))),
            );
            for &(index, anchor_index) in &gpu_draws {
                self.gpu_cov.write_draw(
                    index,
                    inst_base + anchor_index,
                    &mut surf.frame.instances[anchor_index as usize],
                );
            }
            self.gpu_draw_ranges = gpu_draws;
        }
        surf.inst_base = inst_base;
        surf.globals_base = globals_base;
        // Appended `KIND_POLYGON` slots store the painter index locally;
        // shift it into the shared frame buffer's coordinates.
        if inst_base != 0 {
            for range in surf.frame.passes.iter().flat_map(|p| p.tier_ranges.iter()) {
                for index in range.clone() {
                    let inst =
                        &mut surf.frame.instances[usize::try_from(index).unwrap_or(usize::MAX)];
                    inst.meta[2] += inst_base;
                }
            }
        }
        {
            let atlas = &self.atlas;
            if atlas.generation() != self.bound_atlas {
                diag::bind_groups_dropped(&self.device, 1, "atlas generation");
                self.bind0 = make_bind0(
                    &self.device,
                    &self.layout0,
                    &EngineBuffers {
                        globals: &self.globals,
                        instances: &self.instances,
                        stops: &self.stops,
                        arena: self.gpu_cov.arena().or(self.arena_placeholder.as_ref()),
                        image_decode: &self.image_decode,
                    },
                    atlas,
                );
                self.bound_atlas = atlas.generation();
                self.bound_arena_gen = self.gpu_cov.arena_generation();
                self.glyph_fast_bind0 = None;
                self.invalidate_painter_replays();
            }
        }
        // Buffers grown above leave `bind0` stale; rebuild when capacity
        // changed since the bind group was built.
        if self.instances.size() > self.bound_instance_size
            || self.stops.size() > self.bound_stop_size
            || self.globals.size() > self.bound_globals_size
        {
            diag::bind_groups_dropped(&self.device, 1, "buffer growth");
            let atlas = &self.atlas;
            self.bind0 = make_bind0(
                &self.device,
                &self.layout0,
                &EngineBuffers {
                    globals: &self.globals,
                    instances: &self.instances,
                    stops: &self.stops,
                    arena: self.gpu_cov.arena().or(self.arena_placeholder.as_ref()),
                    image_decode: &self.image_decode,
                },
                atlas,
            );
            self.bound_atlas = atlas.generation();
            self.glyph_fast_bind0 = None;
            self.invalidate_painter_replays();
            self.bound_instance_size = self.instances.size();
            self.bound_stop_size = self.stops.size();
            self.bound_globals_size = self.globals.size();
            self.bound_arena_gen = self.gpu_cov.arena_generation();
            #[cfg(all(unix, not(target_vendor = "apple")))]
            {
                self.frame_tables_gen = self.frame_tables_gen.wrapping_add(1);
            }
        }

        Ok(())
    }

    fn finish_picture_coverage(&mut self) {
        self.gpu_cov.finish_pictures();
        self.rebind_coverage_arena();
    }

    fn rebind_coverage_arena(&mut self) {
        if self.gpu_cov.arena_generation() != self.bound_arena_gen {
            #[cfg(not(target_arch = "wasm32"))]
            self.sync_direct_bindings();
            let atlas = &self.atlas;
            diag::bind_groups_dropped(&self.device, 1, "coverage arena");
            self.bind0 = make_bind0(
                &self.device,
                &self.layout0,
                &EngineBuffers {
                    globals: &self.globals,
                    instances: &self.instances,
                    stops: &self.stops,
                    arena: self.gpu_cov.arena().or(self.arena_placeholder.as_ref()),
                    image_decode: &self.image_decode,
                },
                atlas,
            );
            self.bound_atlas = atlas.generation();
            self.bound_arena_gen = self.gpu_cov.arena_generation();
            self.glyph_fast_bind0 = None;
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(direct) = &mut self.direct_uploads {
                direct.invalidate_active_bind0();
            }
            self.invalidate_painter_replays();
        }
    }

    fn invalidate_painter_replays(&mut self) {
        for surface in self.surfaces.values_mut() {
            surface.painter_replays.clear();
        }
    }

    /// Grows each frame-wide buffer once for the frame's whole upload
    /// range, before the frame's first submission — never per surface
    /// mid-frame (#169 A2 on the staging ring).
    fn grow_frame_buffers(&mut self, copies: &[upload::Copy]) {
        let mut passes = 0u64;
        for copy in copies {
            let needed = copy.dst + copy.size;
            match copy.dest {
                upload::Dest::Instances => {
                    self.instances
                        .ensure_capacity(&self.device, "instances", needed);
                }
                upload::Dest::Stops => {
                    self.stops.ensure_capacity(&self.device, "stops", needed);
                }
                upload::Dest::Globals => {
                    if needed > self.globals.size() {
                        self.globals = grow_buffer(
                            &self.device,
                            "globals",
                            &self.globals,
                            needed.next_power_of_two(),
                            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        );
                    }
                    passes = copy.size / 256;
                }
            }
        }
        // The timestamp query set and resolve buffer grow once for the
        // frame's whole pass count; never mid-encoder.
        if self.timestamps && passes > 0 {
            let coverage_passes = u32::from(self.gpu_cov.has_misses());
            self.ensure_query_capacity(
                2 * (u32::try_from(passes).expect("frame pass count fits u32") + coverage_passes),
            );
        }
    }

    /// The frame's upload layout: total capacities needed for each table plus
    /// the staging-buffer copies for storage-backed tables and globals.
    fn upload_layout(&self, dirty: &[&SurfaceFrame<'_>]) -> ((u64, u64), u64, Vec<upload::Copy>) {
        let (mut instance_bytes, mut stops, mut passes) = (0u64, 0u64, 0u64);
        for surf in dirty.iter().filter_map(|sf| self.surfaces.get(&sf.id)) {
            instance_bytes += if surf.frame.compact_glyphs.is_active() {
                surf.frame.compact_glyphs.len() as u64
                    * std::mem::size_of::<instance::CompactGlyph>() as u64
            } else {
                surf.frame.instances.len() as u64 * std::mem::size_of::<instance::Instance>() as u64
            };
            stops += surf.frame.stops.len() as u64;
            passes += surf.frame.passes.len() as u64 + u64::from(surf.frame.reduce_slots());
        }
        let stop_bytes = stops * std::mem::size_of::<instance::Stop>() as u64;
        let global_bytes = passes * 256;
        let sizes = [
            (
                upload::Dest::Instances,
                if self.instances.is_storage() {
                    instance_bytes
                } else {
                    0
                },
            ),
            (
                upload::Dest::Stops,
                if self.stops.is_storage() {
                    stop_bytes
                } else {
                    0
                },
            ),
            (upload::Dest::Globals, global_bytes),
        ];
        let mut src = 0;
        let mut copies = Vec::new();
        for (dest, size) in sizes {
            if size > 0 {
                copies.push(upload::Copy {
                    dest,
                    src,
                    dst: 0,
                    size,
                });
                src += size;
            }
        }
        ((instance_bytes, stop_bytes), src, copies)
    }

    /// Serializes per-pass `Globals` + `resolve`/`reduce` uniform slots for
    /// `surfaces` in pass order into `put`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel sizes are well within f32"
    )]
    fn write_globals_entries<'a>(
        surfaces: impl IntoIterator<Item = &'a SurfaceState>,
        mut put: impl FnMut(&[u8]),
    ) {
        let mut entry = [0u8; 256];
        for surf in surfaces {
            // A staged resolve's draws land in device space; its
            // parameters follow the globals in the same slot.
            let globals = surf.frame.passes.iter().map(|pass| {
                let region = resolve::draw_region(pass);
                (
                    lower::globals(
                        [region[2] as f32, region[3] as f32],
                        [region[0] as f32, region[1] as f32],
                        pass.space,
                    ),
                    resolve::params(pass),
                )
            });
            let globals = globals.enumerate().map(|(index, (mut g, params))| {
                if let Some(origin) = surf.composition.attachment_origin(index) {
                    g.attachment_origin = origin.map(|value| value as f32);
                }
                (g, params)
            });
            for (g, params) in globals {
                let g = bytemuck::bytes_of(&g);
                let params = bytemuck::bytes_of(&params);
                entry[..g.len()].copy_from_slice(g);
                entry[g.len()..g.len() + params.len()].copy_from_slice(params);
                put(&entry);
            }
            // The pyramid steps' slots follow the pass slots: one
            // per reduce, in pass and level order, reading the
            // level above's spec extent.
            for &(index, levels) in &surf.frame.reduces {
                let pass = &surf.frame.passes[index];
                let group = pass
                    .capture
                    .expect("a reduced pass is a capture pass")
                    .group;
                let pyramid = surf.backdrop_groups[&group].spec.capture_pyramid();
                for k in 1..levels {
                    let dst = (
                        pass.region[2].div_ceil(1 << k),
                        pass.region[3].div_ceil(1 << k),
                    );
                    let src = (
                        pass.region[2].div_ceil(1 << (k - 1)),
                        pass.region[3].div_ceil(1 << (k - 1)),
                    );
                    let g = lower::globals([dst.0 as f32, dst.1 as f32], [0.0; 2], pass.space);
                    let params = reduce::params(src, pyramid);
                    let g = bytemuck::bytes_of(&g);
                    let params = bytemuck::bytes_of(&params);
                    entry[..g.len()].copy_from_slice(g);
                    entry[g.len()..g.len() + params.len()].copy_from_slice(params);
                    put(&entry);
                }
            }
        }
    }

    /// Fills the acquired staging slot with this frame's uploads, and writes
    /// texture-backed tables directly through `queue.write_texture`.
    fn write_uploads(&mut self, dirty: &[&SurfaceFrame<'_>], size: u64, copies: &[upload::Copy]) {
        diag::upload(&self.device, "frame staging", size, None);
        if !self.instances.is_storage() {
            let mut dst = 0u64;
            for surf in dirty.iter().filter_map(|sf| self.surfaces.get(&sf.id)) {
                write_surface_instances(&surf.frame, surf.inst_base, |data| {
                    self.instances.write_texture(&self.queue, dst, data);
                    dst += data.len() as u64;
                });
            }
        }
        if !self.stops.is_storage() {
            let mut dst = 0u64;
            for surf in dirty.iter().filter_map(|sf| self.surfaces.get(&sf.id)) {
                let data: &[u8] = bytemuck::cast_slice(&surf.frame.stops);
                self.stops.write_texture(&self.queue, dst, data);
                dst += data.len() as u64;
            }
        }
        if size == 0 {
            return;
        }
        let stage_instances = self.instances.is_storage();
        let stage_stops = self.stops.is_storage();
        let surfaces = &self.surfaces;
        self.uploads.write(size, copies, |bytes| {
            let mut at = 0;
            let mut put = |data: &[u8]| {
                bytes.slice(at..at + data.len()).copy_from_slice(data);
                at += data.len();
            };
            if stage_instances {
                for surf in dirty.iter().filter_map(|sf| surfaces.get(&sf.id)) {
                    write_surface_instances(&surf.frame, surf.inst_base, &mut put);
                }
            }
            if stage_stops {
                for surf in dirty.iter().filter_map(|sf| surfaces.get(&sf.id)) {
                    put(bytemuck::cast_slice(&surf.frame.stops));
                }
            }
            Self::write_globals_entries(
                dirty
                    .iter()
                    .filter_map(|sf| surfaces.get(&sf.id).map(Box::as_ref)),
                put,
            );
        });
    }

    /// Uploads frame tables straight into the active UMA mapped primary-buffer
    /// ring slot, avoiding staging copies and transfer barriers.
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::too_many_lines,
        reason = "single direct-upload slot write covering compact-glyph and full instance layouts"
    )]
    fn upload_frame_direct(
        &mut self,
        dirty: &[&SurfaceFrame<'_>],
        stats: &mut FrameStats,
    ) -> Result<(), RenderError> {
        let (mut instance_bytes, mut instance_reserve_bytes, mut stops, mut passes) =
            (0u64, 0u64, 0u64, 0u64);
        for surf in dirty.iter().filter_map(|sf| self.surfaces.get(&sf.id)) {
            if surf.frame.compact_glyphs.is_active() {
                let bytes = surf.frame.compact_glyphs.len() as u64
                    * std::mem::size_of::<instance::CompactGlyph>() as u64;
                instance_bytes += bytes;
                instance_reserve_bytes += bytes;
            } else {
                let len = surf.frame.instances.len();
                let inst_size = std::mem::size_of::<instance::Instance>() as u64;
                instance_bytes += len as u64 * inst_size;
                let reserve_len = len
                    .max(surf.frame.instances.direct_overflow_need())
                    .max(surf.direct_reserve_floor);
                instance_reserve_bytes += reserve_len as u64 * inst_size;
            }
            stops += surf.frame.stops.len() as u64;
            passes += surf.frame.passes.len() as u64 + u64::from(surf.frame.reduce_slots());
        }
        let stop_bytes = stops * std::mem::size_of::<instance::Stop>() as u64;
        let global_bytes = passes * 256;
        if instance_bytes == 0 && stop_bytes == 0 && global_bytes == 0 {
            return Ok(());
        }
        let defer_bindings = dirty.len() == 1
            && self.surfaces.get(&dirty[0].id).is_some_and(|surf| {
                let fast_ready = surf.fast_pass == FastPassState::Ready
                    || (cfg!(target_vendor = "apple")
                        && surf.frame.passes.len() == 1
                        && surf.frame.passes[0].ranges.len() == 1
                        && surf.frame.passes[0].ranges[0].gpu.is_some()
                        && surf.frame.passes[0].ranges[0].module() == ShaderVariant::CellSimple)
                    || {
                        #[cfg(all(unix, not(target_vendor = "apple")))]
                        {
                            self.vulkan_fast.is_some()
                        }
                        #[cfg(not(all(unix, not(target_vendor = "apple"))))]
                        {
                            false
                        }
                    };
                fast_ready && surf.frame.passes.len() == 1 && !surf.promotes
            });
        if self.timestamps && passes > 0 && (!defer_bindings || self.gpu_cov.has_misses()) {
            let coverage_passes = u32::from(self.gpu_cov.has_misses());
            self.ensure_query_capacity(
                2 * (u32::try_from(passes).expect("frame pass count fits u32") + coverage_passes),
            );
        }
        let wait_sub = {
            let direct = self.direct_uploads.as_mut().expect("checked by caller");
            match direct.acquire(&self.device)? {
                upload::Acquire::Ready => None,
                upload::Acquire::Wait(submission) => Some(submission),
            }
        };
        if let Some(submission) = wait_sub {
            let start = Instant::now();
            self.wait(&submission, "direct upload")?;
            stats.phases.wait_seconds += start.elapsed().as_secs_f64();
            self.direct_uploads
                .as_mut()
                .expect("checked by caller")
                .check_mapped()?;
        }
        let mut direct = self.direct_uploads.take().expect("checked by caller");
        let surfaces = &self.surfaces;
        {
            let scratch = direct.globals_scratch();
            scratch.reserve(usize::try_from(global_bytes).unwrap_or(0));
            Self::write_globals_entries(
                dirty
                    .iter()
                    .filter_map(|sf| surfaces.get(&sf.id).map(Box::as_ref)),
                |data| scratch.extend_from_slice(data),
            );
        }
        let instances_prewritten = dirty.len() == 1
            && surfaces.get(&dirty[0].id).is_some_and(|surf| {
                let direct_ok = if surf.frame.compact_glyphs.is_active() {
                    surf.frame.compact_glyphs.is_direct()
                } else {
                    surf.frame.instances.is_direct()
                };
                direct_ok
                    && surf.inst_base == 0
                    && surf
                        .frame
                        .passes
                        .iter()
                        .all(|pass| !coverage_order(pass) || pass.hoisted_waves.is_empty())
            });
        let outcome = direct.write(
            &self.device,
            upload::DirectInstanceWrite {
                size: instance_bytes,
                reserve_size: instance_reserve_bytes,
                prewritten: instances_prewritten,
            },
            stop_bytes,
            |inst_bytes| {
                let mut at = 0;
                for surf in dirty.iter().filter_map(|sf| surfaces.get(&sf.id)) {
                    write_surface_instances(&surf.frame, surf.inst_base, |data| {
                        if !data.is_empty() {
                            inst_bytes.copy_at(at, data);
                            at += data.len();
                        }
                    });
                }
            },
            |stop_view| {
                let mut at = 0;
                for surf in dirty.iter().filter_map(|sf| surfaces.get(&sf.id)) {
                    let data: &[u8] = bytemuck::cast_slice(&surf.frame.stops);
                    if !data.is_empty() {
                        stop_view.copy_at(at, data);
                        at += data.len();
                    }
                }
            },
        );
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(dead_gen) = outcome.retired_gen
            && let Some(fast) = &mut self.vulkan_fast
        {
            // SAFETY: `direct.acquire()` confirmed the active slot was GPU-idle
            // before `direct.write()` reallocated its buffers and retired
            // `dead_gen`.
            unsafe {
                fast.evict_direct_gen(dead_gen);
            }
        }
        diag::upload(&self.device, "frame direct", outcome.uploaded, None);
        self.direct_uploads = Some(direct);
        self.direct_bindings_synced = false;
        if !defer_bindings {
            self.sync_direct_bindings();
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sync_direct_bindings(&mut self) {
        if self.direct_bindings_synced {
            return;
        }
        let Some(mut direct) = self.direct_uploads.take() else {
            self.direct_bindings_synced = true;
            return;
        };
        let atlas_gen = self.atlas.generation();
        let arena_gen = self.gpu_cov.arena_generation();
        let (inst_buf, stop_buf, glob_buf, bind0) =
            direct.active_bindings(atlas_gen, arena_gen, |inst, stp, glob| {
                let inst_table = FrameTable::Storage(inst.clone());
                let stop_table = FrameTable::Storage(stp.clone());
                make_bind0(
                    &self.device,
                    &self.layout0,
                    &EngineBuffers {
                        globals: glob,
                        instances: &inst_table,
                        stops: &stop_table,
                        arena: self.gpu_cov.arena().or(self.arena_placeholder.as_ref()),
                        image_decode: &self.image_decode,
                    },
                    &self.atlas,
                )
            });
        self.bound_instance_size = inst_buf.size();
        self.bound_stop_size = stop_buf.size();
        self.bound_globals_size = glob_buf.size();
        self.bound_atlas = atlas_gen;
        self.bound_arena_gen = arena_gen;
        self.instances = FrameTable::Storage(inst_buf);
        self.stops = FrameTable::Storage(stop_buf);
        self.globals = glob_buf;
        self.bind0 = bind0;
        self.glyph_fast_bind0 = None;
        self.direct_uploads = Some(direct);
        self.direct_bindings_synced = true;
    }

    /// Stages the frame's uploads; time spent waiting for a staging slot
    /// the GPU has not finished copying out of goes to `wait_seconds`.
    #[cfg(not(target_arch = "wasm32"))]
    fn upload_frame(
        &mut self,
        dirty: &[&SurfaceFrame<'_>],
        stats: &mut FrameStats,
    ) -> Result<(), RenderError> {
        if self.direct_uploads.is_some() {
            return self.upload_frame_direct(dirty, stats);
        }
        let ((instance_bytes, stop_bytes), size, copies) = self.upload_layout(dirty);
        if instance_bytes == 0 && stop_bytes == 0 && size == 0 {
            return Ok(());
        }
        self.instances
            .ensure_capacity(&self.device, "instances", instance_bytes);
        self.stops
            .ensure_capacity(&self.device, "stops", stop_bytes);
        self.grow_frame_buffers(&copies);
        if size > 0
            && let upload::Acquire::Wait(submission) = self.uploads.acquire(&self.device, size)?
        {
            let start = Instant::now();
            self.wait(&submission, "upload staging")?;
            stats.phases.wait_seconds += start.elapsed().as_secs_f64();
            self.uploads.check_mapped()?;
        }
        self.write_uploads(dirty, size, &copies);
        Ok(())
    }

    /// Stages the frame's uploads; time spent waiting for a staging slot
    /// the GPU has not finished copying out of goes to `wait_seconds`.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn upload_frame(
        &mut self,
        dirty: &[&SurfaceFrame<'_>],
        stats: &mut FrameStats,
    ) -> Result<(), RenderError> {
        let ((instance_bytes, stop_bytes), size, copies) = self.upload_layout(dirty);
        if instance_bytes == 0 && stop_bytes == 0 && size == 0 {
            return Ok(());
        }
        self.instances
            .ensure_capacity(&self.device, "instances", instance_bytes);
        self.stops
            .ensure_capacity(&self.device, "stops", stop_bytes);
        self.grow_frame_buffers(&copies);
        if size > 0
            && let upload::Acquire::Wait(submission) = self.uploads.acquire(&self.device, size)?
        {
            tracing::trace!(?submission, "awaiting the upload slot's map");
            let start = Instant::now();
            if let Some(mapped) = self.uploads.take_mapped() {
                browser_wait(mapped, self.wait_timeout, "upload staging").await?;
            }
            stats.phases.wait_seconds += start.elapsed().as_secs_f64();
            self.uploads.check_mapped()?;
        }
        self.write_uploads(dirty, size, &copies);
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "pixel sizes and the validated display scale fit f32"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "filters and filter_pipelines are passed separately from GpuCore to keep GpuCore: Send"
    )]
    fn encode_surface(
        &mut self,
        filters: &mut filter::Registry,
        filter_pipelines: &std::rc::Rc<filtrate::PipelineCache>,
        id: SurfaceId,
        // The frame this surface is encoded for: the composition
        // attribution's key (#2547), recorded for a planned frame.
        frame: cherenkov::FrameId,
        timing: filtrate::EffectFrameTiming,
        stats: &mut FrameStats,
        #[cfg_attr(not(unix), expect(unused_variables))] allow_fast: bool,
    ) -> Result<(), RenderError> {
        // External pipelines stay lazy until a surface first samples an
        // external frame; the scan stays on the (unchanged) surface state.
        // A previous failed encode may have left acquisitions staged;
        // drop them so this encode's submission can't consume them.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(native) = self.native.as_mut() {
            external::vulkan::cancel_staged(native);
        }
        // The formats this surface's passes draw into: its parts', its
        // scratch layers' and its projected images'.
        let Some(surface_format) = self.surfaces.get(&id).map(|surf| surf.format) else {
            return Ok(());
        };
        let formats = [surface_format, self.scratch_format, WORKING_FORMAT];
        let needs_external = !self.producers.is_empty()
            && self.surfaces[&id]
                .frame
                .passes
                .iter()
                .flat_map(|pass| &pass.ranges)
                .any(|range| matches!(range.image, Some(lower::ImageSource::Content(_))));
        if needs_external {
            self.ensure_external(&formats)?;
        }
        if self
            .surfaces
            .get(&id)
            .is_some_and(|surf| !surf.composed.is_empty())
        {
            self.ensure_projective(&formats)?;
        }
        // Buffers grown during lowering leave `bind0` stale; rebuild when
        // capacity changed since the bind group was built.
        #[cfg(not(target_arch = "wasm32"))]
        let bindings_synced = self.direct_bindings_synced;
        #[cfg(target_arch = "wasm32")]
        let bindings_synced = true;
        if bindings_synced
            && (self.instances.size() > self.bound_instance_size
                || self.stops.size() > self.bound_stop_size
                || self.globals.size() > self.bound_globals_size)
        {
            let atlas = &self.atlas;
            diag::bind_groups_dropped(&self.device, 1, "buffer growth");
            self.bind0 = make_bind0(
                &self.device,
                &self.layout0,
                &EngineBuffers {
                    globals: &self.globals,
                    instances: &self.instances,
                    stops: &self.stops,
                    arena: self.gpu_cov.arena().or(self.arena_placeholder.as_ref()),
                    image_decode: &self.image_decode,
                },
                atlas,
            );
            self.bound_atlas = atlas.generation();
            self.bound_instance_size = self.instances.size();
            self.bound_stop_size = self.stops.size();
            self.bound_globals_size = self.globals.size();
            self.bound_arena_gen = self.gpu_cov.arena_generation();
            #[cfg(all(unix, not(target_vendor = "apple")))]
            {
                self.frame_tables_gen = self.frame_tables_gen.wrapping_add(1);
            }
            self.glyph_fast_bind0 = None;
            self.invalidate_painter_replays();
        }
        // The GPU coverage route (issues #2543, #3081): validate the
        // frame's arena requirement and size the arena and draws
        // buffer before the prologue lands on the encoder below; a
        // moved arena leaves `bind0` stale.
        let gpu_active = self.gpu_cov.has_draws();
        if gpu_active {
            self.gpu_cov.validate_output_sizes(&self.device.limits())?;
            self.gpu_cov.ensure(&self.device)?;
        }
        self.rebind_coverage_arena();
        let surf_passes: u32 = self.surfaces.get(&id).map_or(0, |surf| {
            u32::try_from(surf.frame.passes.len())
                .unwrap_or(u32::MAX)
                .saturating_add(surf.frame.reduce_slots())
        });
        if self.timestamps && self.gpu_cov.needs_prologue() && self.gpu_cov.has_misses() {
            self.ensure_query_capacity(
                2 * self
                    .frame_pass_count
                    .saturating_add(surf_passes)
                    .saturating_add(1),
            );
        }
        let Some(surf) = self.surfaces.get_mut(&id) else {
            return Ok(());
        };
        if let Some(sender) = &self.config.damage_diag {
            let report =
                damage_debug::capture(frame, id, surf.size, &surf.frame, &surf.draw_demand);
            if sender.send(report).is_err() {
                tracing::warn!("damage diagnostic receiver disconnected");
                self.config.damage_diag = None;
            }
        }
        #[cfg(target_os = "android")]
        if surf.promotes {
            surf.part_damage.resize_with(surf.plan.parts(), || {
                cherenkov::damage::Region::new(surf.size)
            });
            for region in &mut surf.part_damage {
                if region.extent() == surf.size {
                    region.clear();
                } else {
                    *region = cherenkov::damage::Region::new(surf.size);
                }
            }
            surf.part_painted.resize_with(surf.plan.parts(), || {
                cherenkov::damage::Region::new(surf.size)
            });
            for region in &mut surf.part_painted {
                if region.extent() == surf.size {
                    region.clear();
                } else {
                    *region = cherenkov::damage::Region::new(surf.size);
                }
            }
            Self::compute_part_painted(&surf.frame, &mut surf.part_painted, surf.size);
        }
        diag::set_surface(Some(id.raw()));
        let inst_base = surf.inst_base;
        // wgpu forbids mixing its encoding API with raw `as_hal_mut`
        // access on one encoder, so every native command buffer — the
        // first-use acquire barriers, the external-frame composition op
        // and the release barriers — is recorded on a dedicated raw
        // encoder and spliced between finished wgpu buffers; queue order
        // inside the single submission preserves the intended sequence.
        let mut buffers: Vec<wgpu::CommandBuffer> = Vec::new();
        if let Some(atlas_upload) = self.atlas.take_pending_upload() {
            buffers.push(atlas_upload);
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let inline_atlas_copies = self.atlas.take_inline_copies();
        // Run any one-time Vulkan fast-pass texture initialization BEFORE
        // creating the frame's CommandEncoder so wgpu-core recycles a single
        // VkCommandPool instead of retaining multiple ~1 MiB pools permanently.
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if allow_fast
            && self.vulkan_fast.is_some()
            && buffers.is_empty()
            && !gpu_active
            && surf.frame.passes.len() == 1
            && surf.frame.external.is_empty()
            && surf.composed.is_empty()
            && surf.realized.is_empty()
            && surf.frame.shadows.is_empty()
            && surf.frame.reduces.is_empty()
            && surf.frame.mips.is_empty()
            && surf.composition.epochs().next().is_none()
            && !surf.promotes
            && surf.format != wgpu::TextureFormat::Rgba32Float
            && !surf.draw_demand.pass(0).is_empty()
        {
            prepare_vulkan_fast_textures(
                &self.device,
                &self.queue,
                surf,
                &mut self.atlas,
                &self.dummy,
                &self.dummy_view,
                &mut self.dummy_state,
            );
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        // When this surface has no external video frames (no external
        // semaphore/event pokes), record staging copies directly at the head
        // of the frame's command encoder so the whole frame submits as one
        // GPU command buffer with zero inter-buffer scheduling bubble.
        let inline_upload = surf.frame.external.is_empty() && !needs_external;
        let uploads = self.uploads.take_copies();
        let mut upload_inline = false;
        let upload_buffer = uploads.and_then(|(staging, copies)| {
            if inline_upload {
                for copy in &copies {
                    match copy.dest {
                        upload::Dest::Instances => self.instances.copy_from_staging(
                            &mut encoder,
                            &staging,
                            copy.src,
                            copy.dst,
                            copy.size,
                        ),
                        upload::Dest::Stops => self.stops.copy_from_staging(
                            &mut encoder,
                            &staging,
                            copy.src,
                            copy.dst,
                            copy.size,
                        ),
                        upload::Dest::Globals => encoder.copy_buffer_to_buffer(
                            &staging,
                            copy.src,
                            &self.globals,
                            copy.dst,
                            copy.size,
                        ),
                    }
                }
                upload_inline = true;
                None
            } else {
                let mut upload_encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("upload staging"),
                        });
                for copy in &copies {
                    match copy.dest {
                        upload::Dest::Instances => self.instances.copy_from_staging(
                            &mut upload_encoder,
                            &staging,
                            copy.src,
                            copy.dst,
                            copy.size,
                        ),
                        upload::Dest::Stops => self.stops.copy_from_staging(
                            &mut upload_encoder,
                            &staging,
                            copy.src,
                            copy.dst,
                            copy.size,
                        ),
                        upload::Dest::Globals => upload_encoder.copy_buffer_to_buffer(
                            &staging,
                            copy.src,
                            &self.globals,
                            copy.dst,
                            copy.size,
                        ),
                    }
                }
                Some(upload_encoder.finish())
            }
        });
        // Group-1 bind groups persist across frames, keyed by
        // (source scratch, backdrop-needed, image, mask texture); the
        // stamp rebuilds them when a scratch/backdrop texture, the image
        // set, or the mask textures changed.
        let stamp = (
            surf.bind_gen,
            self.images_gen,
            self.atlas.mask_texture_generation(),
        );
        if surf.binds1_stamp != stamp {
            let dropped = surf.binds1.len() as u64;
            if dropped > 0 {
                diag::bind_groups_dropped(&self.device, dropped, "stamp change");
            }
            surf.binds1.clear();
            surf.painter_replays.clear();
            surf.binds1_stamp = stamp;
        }
        if !surf.painter_replays.is_empty() {
            surf.painter_replays
                .retain(|index, _| *index < surf.frame.passes.len());
        }
        let mask_gen = self.atlas.mask_texture_generation();
        if !surf.projective.is_empty() {
            for entry in surf.projective.values_mut().flatten() {
                entry.retire_binds((surf.bind_gen, mask_gen));
            }
        }
        // Decision S2: the whole frame's coverage dispatch runs once,
        // in this encoder ahead of the raster passes — whichever dirty
        // surface is encoded first records it (#2543).
        let prologue_recorded = self.gpu_cov.needs_prologue();
        #[cfg(target_vendor = "apple")]
        let mut direct_prologue = false;
        #[cfg(target_vendor = "apple")]
        let mut prologue_ts_slot: Option<usize> = None;
        if prologue_recorded {
            // Only a coverage miss records a compute pass: all-hit
            // frames need just the count-word copies (#3081).
            let misses = self.gpu_cov.has_misses();
            #[cfg(target_vendor = "apple")]
            let fast_cov_ready = allow_fast
                && gpu_active
                && buffers.is_empty()
                && upload_buffer.is_none()
                && !upload_inline
                && surf.fast_pass == FastPassState::Ready
                && surf.frame.passes.len() == 1
                && surf.frame.external.is_empty()
                && surf.composed.is_empty()
                && surf.realized.is_empty()
                && surf.frame.shadows.is_empty()
                && surf.frame.reduces.is_empty()
                && surf.frame.mips.is_empty()
                && surf.composition.epochs().next().is_none()
                && !surf.promotes
                && surf.format != wgpu::TextureFormat::Rgba32Float
                && !surf.draw_demand.pass(0).is_empty()
                && !surf.frame.compact_glyphs.is_active()
                && surf.repaint_clears.instance(0).is_none()
                && {
                    let pass = &surf.frame.passes[0];
                    let full_rect = [0, 0, surf.size.0, surf.size.1];
                    pass.target == Target::Part(0)
                        && pass.region == full_rect
                        && pass.capture.is_none()
                        && pass.backdrop_copy.is_none()
                        && resolve::of(pass).is_none()
                        && pass.ranges.len() == 1
                        && pass.ranges[0].gpu.is_some()
                        && pass.ranges[0].module() == ShaderVariant::CellSimple
                        && pass.ranges[0].pipeline == PipelineKind::SrcOver
                        && pass.ranges[0].source.is_none()
                        && pass.ranges[0].image.is_none()
                        && pass.ranges[0].mask.is_none()
                        && {
                            let scissors = repaint::Scissors::new(
                                surf.draw_demand.raster_pass(0),
                                pass.region,
                            );
                            let mut rects = scissors.rectangles();
                            matches!((rects.next(), rects.next()), (Some(rect), None) if rect == full_rect)
                        }
                };
            #[cfg(target_vendor = "apple")]
            if let Some(fast) = self.metal_fast.as_mut() {
                match self.gpu_cov.record_prologue_metal(
                    fast,
                    &mut encoder,
                    self.timestamps && fast_cov_ready,
                ) {
                    FastEncode::Skipped => {}
                    FastEncode::Untimed => {
                        direct_prologue = true;
                        if !fast_cov_ready {
                            buffers.push(split_encoder(&mut encoder, &self.device));
                        }
                    }
                    FastEncode::Timed(slot) => {
                        direct_prologue = true;
                        prologue_ts_slot = Some(slot as usize);
                        if !fast_cov_ready {
                            buffers.push(split_encoder(&mut encoder, &self.device));
                        }
                    }
                }
            }
            #[cfg(target_vendor = "apple")]
            let run_wgpu_prologue = !direct_prologue;
            #[cfg(not(target_vendor = "apple"))]
            let run_wgpu_prologue = true;
            if run_wgpu_prologue {
                let first_query = self.query_base + 2 * self.frame_pass_count;
                let timestamp_writes =
                    self.query_set.as_ref().filter(|_| misses).map(|query_set| {
                        wgpu::ComputePassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(first_query),
                            end_of_pass_write_index: Some(first_query + 1),
                        }
                    });
                if misses {
                    self.frame_pass_count += 1;
                    if self.timestamps {
                        self.pass_meta.push(PassMeta {
                            name: std::borrow::Cow::Borrowed("coverage"),
                            width: 0,
                            height: 0,
                            format: "compute",
                        });
                    }
                }
                self.gpu_cov.record_prologue(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    self.shader_delivery,
                    timestamp_writes,
                );
            }
        }
        let mut i = 0;
        // The pyramid steps' globals-slot index within this surface:
        // `write_uploads` lays them out in pass and level order after the
        // pass slots.
        let mut reduce_slot = 0u32;
        // Composition attribution (#2547) collects only with a sink
        // installed; the flag is the whole cost of the disabled path.
        #[cfg(unix)]
        let attribute = self.config.composition_diag.is_some();
        // Only an executor creates tile pipelines, so where there is
        // none this stays the empty list the report carries (#2549).
        #[cfg(unix)]
        let mut tile_pipelines = Vec::new();
        #[cfg(not(unix))]
        let tile_pipelines = Vec::new();
        // The Vulkan executor's frame: its descriptor pools are taken
        // for the duration of this surface's own submission, and the
        // resource identities its sets are written against are frozen
        // here. A surface with no epoch to record opens none, so an
        // unplanned frame costs nothing (#2191).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let tile_frame = if surf.composition.epochs().next().is_some() {
            match self.tile_mirror.ensure_ready(
                &self.device,
                &self.adapter,
                self.config.pipeline_cache.as_deref(),
            )? {
                Some(mirror) => {
                    mirror
                        .begin_frame(composite::vulkan::mirror::Stamp {
                            bind_gen: surf.bind_gen,
                            images_gen: self.images_gen,
                            mask_gen,
                        })
                        .map_err(|e| RenderError::Render(format!("tile composition: {e}")))?;
                    true
                }
                None => false,
            }
        } else {
            false
        };
        #[cfg(unix)]
        let mut fast_encoded = false;
        #[cfg(not(unix))]
        let fast_encoded = false;
        #[cfg(unix)]
        if allow_fast
            && surf.fast_pass == FastPassState::Ready
            && {
                #[cfg(all(unix, not(target_vendor = "apple")))]
                {
                    self.atlas.is_texture_initialized()
                }
                #[cfg(target_vendor = "apple")]
                {
                    true
                }
            }
            && buffers.is_empty()
            && upload_buffer.is_none()
            && !upload_inline
            && !gpu_active
            && surf.frame.passes.len() == 1
            && surf.frame.external.is_empty()
            && surf.composed.is_empty()
            && surf.realized.is_empty()
            && surf.frame.shadows.is_empty()
            && surf.frame.reduces.is_empty()
            && surf.frame.mips.is_empty()
            && surf.composition.epochs().next().is_none()
            && !surf.promotes
            && surf.format != wgpu::TextureFormat::Rgba32Float
            && !surf.draw_demand.pass(0).is_empty()
        {
            let pass = &surf.frame.passes[0];
            let full_rect = [0, 0, surf.size.0, surf.size.1];
            let inline_clear = surf.repaint_clears.instance(0);
            let single_scissor = if pass.target == Target::Part(0)
                && pass.region == full_rect
                && pass.capture.is_none()
                && pass.backdrop_copy.is_none()
                && resolve::of(pass).is_none()
                && !coverage_order(pass)
            {
                let scissors = repaint::Scissors::new(surf.draw_demand.raster_pass(0), pass.region);
                let mut rects = scissors.rectangles();
                match (rects.next(), rects.next()) {
                    (Some(rect), None)
                        if rect[2] > 0
                            && rect[3] > 0
                            && (rect == full_rect
                                || pass.clear.is_none()
                                || inline_clear.is_some()) =>
                    {
                        Some(rect)
                    }
                    _ => None,
                }
            } else {
                None
            };
            if let Some(scissor) = single_scissor {
                let mut draws = [FastDraw {
                    variant: FastVariant::Simple,
                    first_instance: 0,
                    instance_count: 0,
                }; 8];
                let mut draw_len = 0usize;
                let mut fast_eligible = true;
                if let Some(clear_idx) = inline_clear {
                    draws[0] = FastDraw {
                        variant: FastVariant::SimpleReplace,
                        first_instance: inst_base + clear_idx,
                        instance_count: 1,
                    };
                    draw_len = 1;
                }
                for range in &pass.ranges {
                    let Some(variant) = (if range.pipeline == PipelineKind::SrcOver
                        && range.source.is_none()
                        && range.image.is_none()
                        && range.mask.is_none()
                        && range.gpu.is_none()
                    {
                        match range.variant {
                            ShaderVariant::Simple => Some(FastVariant::Simple),
                            ShaderVariant::Shadow => Some(FastVariant::Shadow),
                            ShaderVariant::Gradient => Some(FastVariant::Gradient),
                            _ => None,
                        }
                    } else {
                        None
                    }) else {
                        fast_eligible = false;
                        break;
                    };
                    let start = inst_base + range.instances.start;
                    let count = range.instances.end.saturating_sub(range.instances.start);
                    if count == 0 {
                        continue;
                    }
                    if draw_len > 0
                        && draws[draw_len - 1].variant == variant
                        && draws[draw_len - 1].first_instance + draws[draw_len - 1].instance_count
                            == start
                    {
                        draws[draw_len - 1].instance_count += count;
                    } else if draw_len < draws.len() {
                        draws[draw_len] = FastDraw {
                            variant,
                            first_instance: start,
                            instance_count: count,
                        };
                        draw_len += 1;
                    } else {
                        fast_eligible = false;
                        break;
                    }
                }
                if fast_eligible {
                    let globals_offset = surf.globals_base * 256;
                    let format_i = format_slot(surf.format);
                    let compact = surf.frame.compact_glyphs.is_active();
                    let is_single_full_simple = scissor == full_rect
                        && inline_clear.is_none()
                        && (draw_len == 0
                            || (draw_len == 1 && draws[0].variant == FastVariant::Simple));
                    let pass_clear = pass.clear.filter(|_| inline_clear.is_none());
                    let drawn_calls: u32 = draws[..draw_len]
                        .iter()
                        .filter(|d| d.instance_count > 0)
                        .count()
                        .try_into()
                        .expect("draw count fits u32");
                    #[cfg(target_vendor = "apple")]
                    let fast_res = if let Some(fast) = &mut self.metal_fast
                        && let Some((glob, inst, stops)) = self
                            .direct_uploads
                            .as_ref()
                            .and_then(upload::DirectUploads::active_raw_mtl)
                    {
                        if is_single_full_simple {
                            let (first_instance, instance_count) = if draw_len == 1 {
                                (draws[0].first_instance, draws[0].instance_count)
                            } else {
                                (inst_base, 0)
                            };
                            if compact {
                                fast.encode_glyph_fast(
                                    &mut encoder,
                                    id,
                                    &surf.target,
                                    surf.format,
                                    format_i,
                                    pass_clear,
                                    glob,
                                    globals_offset as usize,
                                    inst,
                                    self.atlas.texture(),
                                    self.atlas.generation(),
                                    first_instance as usize,
                                    instance_count as usize,
                                    self.timestamps,
                                )
                            } else {
                                let analytic = painter_analytic(pass);
                                let rect_only =
                                    (pass.vertex_flags & lower::PASS_GENERAL_SHAPE) == 0;
                                let vertex_count = if analytic {
                                    if (pass.vertex_flags & lower::PASS_OUTSET_HULL) == 0 {
                                        4u32
                                    } else {
                                        8u32
                                    }
                                } else {
                                    6u32
                                };
                                fast.encode(
                                    &mut encoder,
                                    id,
                                    &surf.target,
                                    surf.format,
                                    format_i,
                                    pass_clear,
                                    glob,
                                    globals_offset as usize,
                                    inst,
                                    stops,
                                    self.atlas.texture(),
                                    self.atlas.generation(),
                                    analytic,
                                    rect_only,
                                    vertex_count as usize,
                                    first_instance as usize,
                                    instance_count as usize,
                                    self.timestamps,
                                )
                            }
                        } else if !compact {
                            fast.encode_multi(
                                &mut encoder,
                                id,
                                &surf.target,
                                surf.format,
                                format_i,
                                pass_clear,
                                scissor,
                                scissor != full_rect,
                                glob,
                                globals_offset as usize,
                                inst,
                                stops,
                                self.atlas.texture(),
                                self.atlas.generation(),
                                &draws[..draw_len],
                                self.timestamps,
                            )
                        } else {
                            FastEncode::Skipped
                        }
                    } else {
                        FastEncode::Skipped
                    };
                    #[cfg(all(unix, not(target_vendor = "apple")))]
                    let fast_res = if let Some(fast) = &mut self.vulkan_fast
                        && let Some((glob, inst, stops, direct_gen)) = self
                            .direct_uploads
                            .as_ref()
                            .and_then(upload::DirectUploads::active_raw_vk)
                    {
                        if is_single_full_simple {
                            let (first_instance, instance_count) = if draw_len == 1 {
                                (draws[0].first_instance, draws[0].instance_count)
                            } else {
                                (inst_base, 0)
                            };
                            if compact {
                                fast.encode_glyph_fast(
                                    &mut encoder,
                                    id,
                                    &surf.view,
                                    surf.size.0,
                                    surf.size.1,
                                    surf.format,
                                    format_i,
                                    pass_clear,
                                    direct_gen,
                                    glob,
                                    globals_offset,
                                    inst,
                                    self.atlas.texture(),
                                    self.atlas.view(),
                                    self.atlas.generation(),
                                    &inline_atlas_copies,
                                    first_instance,
                                    instance_count,
                                    self.timestamps,
                                )
                            } else if let Some(arena) =
                                self.gpu_cov.arena().or(self.arena_placeholder.as_ref())
                            {
                                let analytic = painter_analytic(pass);
                                let rect_only =
                                    (pass.vertex_flags & lower::PASS_GENERAL_SHAPE) == 0;
                                let vertex_count = if analytic {
                                    if (pass.vertex_flags & lower::PASS_OUTSET_HULL) == 0 {
                                        4u32
                                    } else {
                                        8u32
                                    }
                                } else {
                                    6u32
                                };
                                fast.encode(
                                    &mut encoder,
                                    id,
                                    &surf.view,
                                    surf.size.0,
                                    surf.size.1,
                                    surf.format,
                                    format_i,
                                    pass_clear,
                                    direct_gen,
                                    glob,
                                    globals_offset,
                                    inst,
                                    stops,
                                    arena,
                                    &self.image_decode,
                                    self.atlas.texture(),
                                    self.atlas.view(),
                                    &self.dummy_view,
                                    self.atlas.generation(),
                                    self.gpu_cov.arena_generation(),
                                    &inline_atlas_copies,
                                    analytic,
                                    rect_only,
                                    vertex_count,
                                    first_instance,
                                    instance_count,
                                    self.timestamps,
                                )
                            } else {
                                FastEncode::Skipped
                            }
                        } else if !compact
                            && let Some(arena) =
                                self.gpu_cov.arena().or(self.arena_placeholder.as_ref())
                        {
                            fast.encode_multi(
                                &mut encoder,
                                id,
                                &surf.view,
                                surf.size.0,
                                surf.size.1,
                                surf.format,
                                format_i,
                                pass_clear,
                                scissor,
                                direct_gen,
                                glob,
                                globals_offset,
                                inst,
                                stops,
                                arena,
                                &self.image_decode,
                                self.atlas.texture(),
                                self.atlas.view(),
                                &self.dummy_view,
                                self.atlas.generation(),
                                self.gpu_cov.arena_generation(),
                                &inline_atlas_copies,
                                &draws[..draw_len],
                                self.timestamps,
                            )
                        } else {
                            FastEncode::Skipped
                        }
                    } else {
                        FastEncode::Skipped
                    };
                    match fast_res {
                        FastEncode::Skipped => {}
                        FastEncode::Untimed | FastEncode::Timed(_) => {
                            if let FastEncode::Timed(slot) = fast_res {
                                self.fast_ts = Some(FastTsRecord {
                                    slot,
                                    width: surf.size.0,
                                    height: surf.size.1,
                                    format: format_name(surf.format),
                                });
                            }
                            stats.passes += 1;
                            stats.draws += drawn_calls;
                            fast_encoded = true;
                            i = surf.frame.passes.len();
                        }
                    }
                }
            }
        }
        #[cfg(target_vendor = "apple")]
        if !fast_encoded
            && allow_fast
            && gpu_active
            && (buffers.is_empty() || (direct_prologue && buffers.len() == 1))
            && upload_buffer.is_none()
            && !upload_inline
            && surf.frame.passes.len() == 1
            && surf.frame.external.is_empty()
            && surf.composed.is_empty()
            && surf.realized.is_empty()
            && surf.frame.shadows.is_empty()
            && surf.frame.reduces.is_empty()
            && surf.frame.mips.is_empty()
            && surf.composition.epochs().next().is_none()
            && !surf.promotes
            && surf.format != wgpu::TextureFormat::Rgba32Float
            && !surf.draw_demand.pass(0).is_empty()
            && !surf.frame.compact_glyphs.is_active()
            && surf.repaint_clears.instance(0).is_none()
        {
            let pass = &surf.frame.passes[0];
            let full_rect = [0, 0, surf.size.0, surf.size.1];
            let full_scissor = pass.target == Target::Part(0)
                && pass.region == full_rect
                && pass.capture.is_none()
                && pass.backdrop_copy.is_none()
                && resolve::of(pass).is_none()
                && {
                    let scissors =
                        repaint::Scissors::new(surf.draw_demand.raster_pass(0), pass.region);
                    let mut rects = scissors.rectangles();
                    matches!((rects.next(), rects.next()), (Some(rect), None) if rect == full_rect)
                };
            if full_scissor
                && (surf.fast_pass == FastPassState::Ready || pass.clear.is_some())
                && pass.ranges.len() == 1
                && let Some(g) = pass.ranges[0].gpu
                && pass.ranges[0].module() == ShaderVariant::CellSimple
                && pass.ranges[0].pipeline == PipelineKind::SrcOver
                && pass.ranges[0].source.is_none()
                && pass.ranges[0].image.is_none()
                && pass.ranges[0].mask.is_none()
                && let Some(fast) = &mut self.metal_fast
                && let Some((glob, inst, _stops)) = self
                    .direct_uploads
                    .as_ref()
                    .and_then(upload::DirectUploads::active_raw_mtl)
                && let Some((arena_mtl, draws_mtl)) = self.gpu_cov.raw_mtl()
            {
                let fast_clear = if surf.fast_pass == FastPassState::NeedsInit {
                    let [r, g_c, b, a] = pass.clear.expect("clear checked above");
                    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("gpu cov target init"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &surf.view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: f64::from(r),
                                    g: f64::from(g_c),
                                    b: f64::from(b),
                                    a: f64::from(a),
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    }));
                    buffers.push(split_encoder(&mut encoder, &self.device));
                    None
                } else {
                    if prologue_recorded && !direct_prologue {
                        buffers.push(split_encoder(&mut encoder, &self.device));
                    }
                    pass.clear
                };
                let globals_offset = (surf.globals_base * 256) as usize;
                let format_i = format_slot(surf.format);
                let indirect_offset =
                    (gpu_cov::GpuCoverage::draw_base(g) + u64::from(gpu_cov::ARGS_OPAQUE)) as usize;
                let fast_res = fast.encode_gpu_cov(
                    &mut encoder,
                    id,
                    &surf.target,
                    surf.format,
                    format_i,
                    fast_clear,
                    glob,
                    globals_offset,
                    inst,
                    arena_mtl,
                    draws_mtl,
                    indirect_offset,
                    self.timestamps && (!prologue_recorded || direct_prologue),
                    prologue_ts_slot,
                );
                match fast_res {
                    FastEncode::Skipped => {}
                    FastEncode::Untimed | FastEncode::Timed(_) => {
                        if let FastEncode::Timed(slot) = fast_res {
                            self.fast_ts = Some(FastTsRecord {
                                slot,
                                width: surf.size.0,
                                height: surf.size.1,
                                format: format_name(surf.format),
                            });
                        }
                        surf.fast_pass = FastPassState::Ready;
                        stats.passes += 1;
                        stats.draws += 1;
                        fast_encoded = true;
                        i = surf.frame.passes.len();
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !fast_encoded {
            #[cfg(target_vendor = "apple")]
            if direct_prologue && buffers.is_empty() {
                buffers.push(split_encoder(&mut encoder, &self.device));
            }
            if !self.direct_bindings_synced {
                self.sync_direct_bindings();
            }
            if self.timestamps && surf_passes > 0 {
                self.ensure_query_capacity(2 * self.frame_pass_count.saturating_add(surf_passes));
            }
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let mut part0_rendered = false;
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if !fast_encoded && !inline_atlas_copies.is_empty() {
            let src_buf = self.instances.storage_buffer();
            let atlas_tex = self.atlas.texture();
            for c in &inline_atlas_copies {
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: src_buf,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: c.buffer_offset,
                            bytes_per_row: Some(c.bytes_per_row),
                            rows_per_image: Some(c.h),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: atlas_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: c.x,
                            y: c.y,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: c.w,
                        height: c.h,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        if !fast_encoded && self.surfaces[&id].frame.compact_glyphs.is_active() {
            let layout0 = self.glyph_fast_layout0.get_or_insert_with(|| {
                self.device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("glyph fast data"),
                        entries: &layout_entries(bindings::GLYPH_FAST_GROUP0),
                    })
            });
            let pipe_layout = self.glyph_fast_pipeline_layout.get_or_insert_with(|| {
                self.device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("glyph fast"),
                        bind_group_layouts: &[Some(layout0)],
                        immediate_size: 0,
                    })
            });
            let format_i = format_slot(surface_format);
            if self.glyph_fast_pipelines[format_i].is_none() {
                let program = self
                    .shader_delivery
                    .glyph_fast_program(&self.device, surface_format);
                let component = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                };
                self.glyph_fast_pipelines[format_i] = Some(self.device.create_render_pipeline(
                    &wgpu::RenderPipelineDescriptor {
                        label: Some("glyph fast"),
                        layout: Some(pipe_layout),
                        vertex: wgpu::VertexState {
                            module: &program.vertex,
                            entry_point: Some(program.vertex_entry),
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                            buffers: &[],
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &program.fragment,
                            entry_point: Some(program.fragment_entry),
                            compilation_options: wgpu::PipelineCompilationOptions::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: surface_format,
                                blend: Some(wgpu::BlendState {
                                    color: component,
                                    alpha: component,
                                }),
                                write_mask: wgpu::ColorWrites::ALL,
                            })],
                        }),
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleStrip,
                            ..Default::default()
                        },
                        depth_stencil: None,
                        multisample: wgpu::MultisampleState::default(),
                        multiview_mask: None,
                        cache: self.pipeline_cache.handle.as_ref(),
                    },
                ));
                #[cfg(all(unix, not(target_vendor = "apple")))]
                purge_android_allocator();
            }
            if self.glyph_fast_bind0.is_none() {
                self.glyph_fast_bind0 =
                    Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("glyph fast bind0"),
                        layout: layout0,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                    buffer: &self.globals,
                                    offset: 0,
                                    size: std::num::NonZeroU64::new(32),
                                }),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: self.instances.binding_resource(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(self.atlas.view()),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: wgpu::BindingResource::Sampler(&self.group1.sampler),
                            },
                        ],
                    }));
            }
            let surf = self.surfaces.get_mut(&id).expect("surface checked above");
            if surf.draw_demand.pass(0).is_empty() {
                stats.passes_culled += 1;
            } else {
                let pass = &surf.frame.passes[0];
                let pass_index = self.frame_pass_count;
                self.frame_pass_count += 1;
                let begin_index = self.query_base + 2 * pass_index;
                let end_index = begin_index + 1;
                if self.timestamps {
                    self.pass_meta.push(PassMeta {
                        name: std::borrow::Cow::Borrowed("surface"),
                        width: pass.region[2],
                        height: pass.region[3],
                        format: format_name(surface_format),
                    });
                }
                if self.pass_start_on_encoder
                    && let Some(query_set) = &self.query_set
                {
                    encoder.write_timestamp(query_set, begin_index);
                }
                let timestamp_writes =
                    self.query_set
                        .as_ref()
                        .map(|query_set| wgpu::RenderPassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: (!self.pass_start_on_encoder)
                                .then_some(begin_index),
                            end_of_pass_write_index: Some(end_index),
                        });
                let load = match pass.clear {
                    Some([red, green, blue, alpha]) => wgpu::LoadOp::Clear(wgpu::Color {
                        r: f64::from(red),
                        g: f64::from(green),
                        b: f64::from(blue),
                        a: f64::from(alpha),
                    }),
                    None => wgpu::LoadOp::Load,
                };
                let scissors = repaint::Scissors::new(surf.draw_demand.raster_pass(0), pass.region);
                let raster_draws = scissors.draw_count();
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("glyph fast pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &surf.view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load,
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                #[cfg(all(unix, not(target_vendor = "apple")))]
                {
                    part0_rendered = true;
                }
                let offset = surf.globals_base * 256;
                render_pass.set_pipeline(
                    self.glyph_fast_pipelines[format_i]
                        .as_ref()
                        .expect("glyph fast pipeline ready"),
                );
                render_pass.set_bind_group(
                    0,
                    self.glyph_fast_bind0
                        .as_ref()
                        .expect("glyph fast bind0 ready"),
                    &[offset],
                );
                let mut ri = 0;
                while ri < pass.ranges.len() {
                    let start = pass.ranges[ri].instances.start;
                    let mut end = pass.ranges[ri].instances.end;
                    while ri + 1 < pass.ranges.len() && pass.ranges[ri + 1].instances.start == end {
                        ri += 1;
                        end = pass.ranges[ri].instances.end;
                    }
                    if end > start {
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw(0..4, (inst_base + start)..(inst_base + end));
                        });
                        stats.draws += raster_draws;
                    }
                    ri += 1;
                }
                stats.passes += 1;
            }
            i = surf.frame.passes.len();
        }
        // The hal adapter handle is bound before `surf` borrows the
        // renderer: the native pass maps target formats through it inside
        // the encode loop (#166).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let hal_adapter = (!fast_encoded && needs_external && self.native.is_some())
            // SAFETY: `self.adapter` is the engine's own wgpu adapter,
            // live for the borrow; Vulkan is asserted by `expect`.
            .then(|| unsafe { self.adapter.as_hal::<wgpu::hal::vulkan::Api>() }.expect("vulkan"));
        let factory = PipelineFactory {
            device: &self.device,
            config: &self.config,
            layout: &self.pipeline_layout,
            cache: self.pipeline_cache.handle.as_ref(),
            delivery: self.shader_delivery,
        };
        let surf = self.surfaces.get_mut(&id).expect("surface checked above");
        while i < surf.frame.passes.len() {
            let end = surf
                .composition
                .epoch_at(i)
                .map_or(i + 1, |epoch| epoch.passes.end);
            if (i..end).all(|pass| surf.draw_demand.pass(pass).is_empty()) {
                stats.passes_culled += u32::try_from(end - i).expect("frame pass count fits u32");
                reduce_slot += surf
                    .frame
                    .reduces
                    .iter()
                    .filter(|(pass, _)| (i..end).contains(pass))
                    .map(|(_, levels)| levels - 1)
                    .sum::<u32>();
                i = end;
                continue;
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(epoch) = surf.composition.epoch_at(i) {
                let end = epoch.passes.end;
                if surf.composition.images[epoch.output.0].target == Target::Part(0) {
                    part0_rendered = true;
                }
                let pass_index = self.frame_pass_count;
                self.frame_pass_count += 1;
                if self.timestamps {
                    self.pass_meta.push(PassMeta {
                        name: "tile composition".into(),
                        width: epoch.region[2],
                        height: epoch.region[3],
                        format: "rgba16float",
                    });
                }
                #[cfg(target_os = "android")]
                let written = {
                    let first_output = epoch
                        .ops
                        .iter()
                        .find(|op| op.target == 0)
                        .expect("an epoch writes its output");
                    (
                        surf.composition.images[epoch.output.0].target,
                        first_output.pass,
                        epoch.region,
                    )
                };
                composite::vulkan::exec::encode(
                    self.tile_mirror
                        .ready_mut()
                        .expect("the epoch was planned and mirror initialized"),
                    &composite::vulkan::exec::Resources {
                        device: &self.device,
                        globals: &self.globals,
                        instances: self.instances.storage_buffer(),
                        stops: self.stops.storage_buffer(),
                        image_decode: &self.image_decode,
                        dummy: &self.dummy_view,
                        dummy_texture: &self.dummy,
                        images: &self.images,
                        bitmaps: &self.bitmaps,
                        atlas: &self.atlas,
                    },
                    surf,
                    self.images_gen,
                    i,
                    composite::vulkan::exec::Recording {
                        #[cfg(feature = "parallel")]
                        preparation: &self.preparation,
                        encoder: &mut encoder,
                        buffers: &mut buffers,
                        timestamps: self.query_set.as_ref().map(|query_set| {
                            (
                                query_set,
                                self.query_base + 2 * pass_index,
                                self.query_base + 2 * pass_index + 1,
                            )
                        }),
                        stats,
                        pipelines: attribute.then_some(&mut tile_pipelines),
                    },
                )
                .map_err(|e| RenderError::Render(format!("tile composition: {e}")))?;
                #[cfg(target_os = "android")]
                if surf.promotes
                    && let (Target::Part(part), first, region) = written
                {
                    for [x, y, w, h] in
                        repaint::Scissors::new(surf.draw_demand.pass(first), region).rectangles()
                    {
                        surf.part_damage[part as usize].add(x + region[0], y + region[1], w, h);
                    }
                }
                stats.passes += 1;
                i = end;
                continue;
            }
            #[cfg(target_vendor = "apple")]
            if let Some(epoch) = surf.composition.epoch_at(i) {
                let end = epoch.passes.end;
                let pass_index = self.frame_pass_count;
                self.frame_pass_count += 1;
                if self.timestamps {
                    self.pass_meta.push(PassMeta {
                        name: "tile composition".into(),
                        width: epoch.region[2],
                        height: epoch.region[3],
                        format: "rgba16float",
                    });
                }
                composite::metal::encode(
                    &mut self.tile_executor,
                    &composite::metal::Resources {
                        device: &self.device,
                        layout: &self.pipeline_layout,
                        group1: &self.group1,
                        dummy: &self.dummy_view,
                        bind0: &self.bind0,
                        images: &self.images,
                        bitmaps: &self.bitmaps,
                        atlas: &self.atlas,
                    },
                    surf,
                    i,
                    composite::metal::Recording {
                        encoder: &mut encoder,
                        timestamps: self.query_set.as_ref().map(|query_set| {
                            wgpu::RenderPassTimestampWrites {
                                query_set,
                                beginning_of_pass_write_index: Some(
                                    self.query_base + 2 * pass_index,
                                ),
                                end_of_pass_write_index: Some(self.query_base + 2 * pass_index + 1),
                            }
                        }),
                        stats,
                        pipelines: attribute.then_some(&mut tile_pipelines),
                    },
                );
                stats.passes += 1;
                i = end;
                continue;
            }
            // First reduced capture of the engine's life builds the
            // resolve pipelines here, like the shadow blur (#170).
            let resolve_draw = if resolve::of(&surf.frame.passes[i]).is_some() {
                let pipelines = self.resolve.get_or_insert_with(|| {
                    resolve::Pipelines::new(
                        &self.device,
                        self.shader_delivery,
                        self.pipeline_cache.clone(),
                    )
                });
                prepare_resolve(&self.device, pipelines, &self.globals, surf, i)?
            } else {
                None
            };
            let pass = &surf.frame.passes[i];
            let coverage_order = coverage_order(pass);
            let painter_analytic = painter_analytic(pass);
            let replayable = !pass.ranges.iter().any(|range| range.gpu.is_some())
                && !coverage_order
                && !painter_analytic
                && (pass.ranges.len() >= 4
                    || (pass.ranges.len() > 1 && surf.draw_demand.pass(i).rectangles().len() > 1))
                && pass.ranges.iter().all(|range| {
                    range.pipeline == PipelineKind::SrcOver
                        && matches!(range.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
                        && range.source.is_none()
                        && range.image.is_none()
                        && range.mask.is_none()
                        // Indirect draws are recorded per frame — a
                        // replayed bundle would bind stale arguments.
                        && range.gpu.is_none()
                });
            if !replayable && !surf.painter_replays.is_empty() {
                surf.painter_replays.remove(&i);
            }
            if coverage_order
                && surf
                    .coverage_depth
                    .as_ref()
                    .is_none_or(|depth| (depth.width, depth.height) != surf.size)
            {
                let depth = create_coverage_depth(&self.device, surf.size);
                tracing::debug!(
                    nominal_bytes = u64::from(surf.size.0) * u64::from(surf.size.1) * 4,
                    resident_bytes = depth.resident_bytes(),
                    "transient coverage depth allocated"
                );
                surf.coverage_depth = Some(depth);
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if let Some(fast) = &mut self.vulkan_fast {
                    fast.invalidate_target(id);
                }
            }
            #[cfg(target_os = "android")]
            if surf.promotes
                && let Target::Part(part) = pass.target
                && (pass.clear.is_some() || !pass.ranges.is_empty())
            {
                for [x, y, w, h] in
                    repaint::Scissors::new(surf.draw_demand.pass(i), pass.region).rectangles()
                {
                    surf.part_damage[part as usize].add(
                        x + pass.region[0],
                        y + pass.region[1],
                        w,
                        h,
                    );
                }
            }
            let (view, texture) = match pass.target {
                Target::Plane(layer) => {
                    let capture = surf.static_layers[&layer]
                        .capture
                        .as_ref()
                        .expect("capture allocated before encode");
                    let (texture, view) = capture
                        .source
                        .as_ref()
                        .expect("capture source allocated before encode");
                    (view, texture)
                }
                Target::Part(n) => {
                    #[cfg(all(unix, not(target_vendor = "apple")))]
                    if n == 0 {
                        part0_rendered = true;
                    }
                    surf.part(n)
                }
                Target::Scratch(_) => {
                    let slot = surf.composition.scratch_slot(i, pass.target);
                    (&surf.scratch[&slot].view, &surf.scratch[&slot].texture)
                }
                // A staged resolve's draws land in the staging texture.
                Target::Backdrop { group, region } => {
                    let group_state = &surf.backdrop_groups[&group];
                    let capture = if resolve::of(pass).is_some() && resolve::staged(pass) {
                        let slot = format_slot(stored_format(
                            pass.capture
                                .expect("a staged resolve implies a capture")
                                .copy_from,
                            surf,
                            i,
                        )?);
                        surf.staging[slot]
                            .as_ref()
                            .expect("staging allocated before encode")
                    } else {
                        &group_state.captures[region as usize].target
                    };
                    (&capture.view, &capture.texture)
                }
                Target::Projected(key) => {
                    let entry = projective_entry(&surf.projective, key);
                    (&entry.levels[0], &entry.texture)
                }
            };
            // A backdrop-group capture first copies its draw region out
            // of its `copy_from` target into the group's capture texture —
            // into the staging texture for a staged resolve. A direct
            // resolve reads `copy_from` in the pass instead.
            let draw_region = resolve::draw_region(pass);
            if let Some(capture) = pass.capture
                && (capture.resolve.is_none() || resolve::staged(pass))
            {
                let (src, sx, sy) = match capture.copy_from {
                    Target::Plane(layer) => (
                        &surf.static_layers[&layer]
                            .capture
                            .as_ref()
                            .expect("allocated capture")
                            .source
                            .as_ref()
                            .expect("capture source allocated before encode")
                            .0,
                        0,
                        0,
                    ),
                    Target::Part(n) => (surf.part(n).1, 0, 0),
                    Target::Projected(key) => {
                        (&projective_entry(&surf.projective, key).texture, 0, 0)
                    }
                    Target::Scratch(_) => (
                        &surf.scratch[&surf.composition.scratch_slot(i, capture.copy_from)].texture,
                        0,
                        0,
                    ),
                    Target::Backdrop { group, region } => {
                        let capture = &surf.backdrop_groups[&group].captures[region as usize];
                        (&capture.target.texture, 0, 0)
                    }
                };
                debug_assert!(draw_region[0] + draw_region[2] <= src.width());
                debug_assert!(draw_region[1] + draw_region[3] <= src.height());
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: src,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: draw_region[0].saturating_sub(sx),
                            y: draw_region[1].saturating_sub(sy),
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: draw_region[2],
                        height: draw_region[3],
                        depth_or_array_layers: 1,
                    },
                );
            }
            let texture = texture.clone();
            let view = view.clone();
            let (texture, view) = (&texture, &view);
            // A blend pass reads the target's prior contents from a copy;
            // the copy must complete before the pass starts. When this pass
            // also clears an untouched target to a uniform colour, clearing
            // the backdrop texture once to that colour produces identical
            // texels without copying out of the target every frame.
            if let Some([bx, by, bw, bh]) = pass.backdrop_copy {
                let slot = blend_backdrop_slot(pass.target, surf, i)?;
                let backdrop = surf.backdrop[slot].as_ref().expect("grown above");
                if let Some(clear) = pass.clear {
                    if surf.backdrop_cleared[slot].map(|c| c.map(f32::to_bits))
                        != Some(clear.map(f32::to_bits))
                    {
                        let _clear_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("blend backdrop clear"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &backdrop.view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: f64::from(clear[0]),
                                        g: f64::from(clear[1]),
                                        b: f64::from(clear[2]),
                                        a: f64::from(clear[3]),
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        surf.backdrop_cleared[slot] = Some(clear);
                    }
                } else {
                    surf.backdrop_cleared[slot] = None;
                    // The copy region is recorded in device space; a scratch
                    // target stores its contents offset by its pass region.
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d {
                                x: bx.saturating_sub(pass.region[0]),
                                y: by.saturating_sub(pass.region[1]),
                                z: 0,
                            },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &backdrop.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: bw,
                            height: bh,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
            let partial_clear = surf.repaint_clears.instance(i);
            let separate_clear = partial_clear.filter(|_| coverage_order);
            let inline_clear = partial_clear.filter(|_| !coverage_order);
            let load = match pass.clear.filter(|_| partial_clear.is_none()) {
                Some([red, green, blue, alpha]) => wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(red),
                    g: f64::from(green),
                    b: f64::from(blue),
                    a: f64::from(alpha),
                }),
                None => wgpu::LoadOp::Load,
            };
            let pass_index = self.frame_pass_count;
            self.frame_pass_count += 1;
            // A pass containing native external ops splits at each op; its
            // beginning sample lands on the first segment and its end
            // sample on the last (reopened) segment, so the recorded GPU
            // time spans the native composition too.
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let native_run = self.native.is_some()
                && !self.producers.is_empty()
                && pass.ranges.iter().any(|range| {
                    matches!(&range.image, Some(lower::ImageSource::Content(id))
                        if self
                            .producers
                            .get(id)
                            .and_then(gpu_content::Producer::current)
                            .and_then(|slot| slot.native_frame())
                            .is_some())
                });
            #[cfg(not(all(unix, not(target_vendor = "apple"))))]
            let native_run = false;
            let begin_index = self.query_base + 2 * pass_index;
            let in_pass_begin =
                (!self.pass_start_on_encoder && separate_clear.is_none()).then_some(begin_index);
            let in_pass_end = (!native_run).then_some(begin_index + 1);
            let timestamp_writes = self
                .query_set
                .as_ref()
                .filter(|_| in_pass_begin.or(in_pass_end).is_some())
                .map(|qs| wgpu::RenderPassTimestampWrites {
                    query_set: qs,
                    beginning_of_pass_write_index: in_pass_begin,
                    end_of_pass_write_index: in_pass_end,
                });
            // Only the timestamp path reads `pass_meta`; skip the
            // allocation when timing is off.
            if self.timestamps {
                self.pass_meta.push(PassMeta {
                    name: match pass.target {
                        Target::Plane(layer) => {
                            std::borrow::Cow::Owned(format!("plane{}", layer.raw()))
                        }
                        Target::Part(0) => std::borrow::Cow::Borrowed("surface"),
                        Target::Part(n) => std::borrow::Cow::Owned(format!("part{n}")),
                        Target::Scratch(i) => std::borrow::Cow::Owned(format!("scratch{i}")),
                        Target::Backdrop { group, region } => {
                            std::borrow::Cow::Owned(format!("backdrop{group}.{region}"))
                        }
                        Target::Projected(key) => std::borrow::Cow::Owned(format!(
                            "projected{}.{}",
                            key.layer.raw(),
                            key.bucket
                        )),
                    },
                    width: pass.region[2],
                    height: pass.region[3],
                    format: format_name(texture.format()),
                });
            }
            let scratch_backdrop = pass.backdrop_copy.is_some();
            // First-use acquisition (#166): for every native generation this
            // pass samples — `Planes`/`ExternalFormat` bound in the native
            // op and `Rgb` bound through wgpu — record the acquire barrier
            // and stage its wait before the pass opens. `stage_acquire`
            // deduplicates generations already staged or owned. The native
            // context is built at frame registration; a missing one is an
            // error, not a skip (#170).
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if !self.producers.is_empty() {
                let gens: Vec<std::sync::Arc<external::vulkan::Generation>> = pass
                    .ranges
                    .iter()
                    .filter_map(|range| match &range.image {
                        Some(lower::ImageSource::Content(id)) => self
                            .producers
                            .get(id)
                            .and_then(gpu_content::Producer::current)
                            .and_then(|slot| {
                                slot.vulkan_frame().map(|frame| frame.generation.clone())
                            }),
                        _ => None,
                    })
                    .collect();
                if !gens.is_empty() {
                    let Some(native) = self.native.as_mut() else {
                        return Err(self.native_missing());
                    };
                    buffers.push(split_encoder(&mut encoder, &self.device));
                    let mut acquire =
                        self.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("acquire"),
                            });
                    // SAFETY: `acquire` is a live Vulkan encoder; the
                    // closure's `cb` is recording, which is
                    // `stage_acquire`'s contract.
                    unsafe {
                        acquire.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                            let hal = hal.expect("vulkan encoder");
                            let cb = hal.raw_handle();
                            for generation in &gens {
                                if let Some(pending) =
                                    external::vulkan::stage_acquire(generation, cb)?
                                {
                                    native.staged.push(pending);
                                }
                            }
                            Ok::<(), external::vulkan::NativeError>(())
                        })
                    }
                    .map_err(|e| RenderError::Render(e.to_string()))?;
                    buffers.push(acquire.finish());
                }
            }
            if self.pass_start_on_encoder
                && let Some(query_set) = &self.query_set
            {
                encoder.write_timestamp(query_set, begin_index);
            }
            if let Some(instance) = separate_clear {
                let bind1 = surf
                    .binds1
                    .entry((None, None, None, None))
                    .or_insert_with(|| {
                        stats.bind_groups_created += 1;
                        make_bind1(
                            &self.device,
                            &self.group1,
                            &self.dummy_view,
                            None,
                            None,
                            None,
                            None,
                        )
                    });
                repaint::ClearDraw {
                    timestamps: self
                        .query_set
                        .as_ref()
                        .filter(|_| !self.pass_start_on_encoder)
                        .map(|query_set| wgpu::RenderPassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(begin_index),
                            end_of_pass_write_index: None,
                        }),
                    pipeline: core_pipeline(
                        &mut self.pipelines,
                        &factory,
                        texture.format(),
                        true,
                        ShaderVariant::Simple,
                    )?,
                    bind0: &self.bind0,
                    bind1,
                    offset: (surf.globals_base + u32::try_from(i).expect("pass index")) * 256,
                    instance: inst_base + instance,
                }
                .encode(
                    &mut encoder,
                    view,
                    &repaint::Scissors::new(surf.draw_demand.raster_pass(i), draw_region),
                );
                stats.passes += 1;
                stats.draws += u32::try_from(surf.draw_demand.pass(i).rectangles().len())
                    .expect("damage rectangle count");
            }
            let scissors = repaint::Scissors::new(surf.draw_demand.raster_pass(i), draw_region);
            let raster_draws = scissors.draw_count();
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: coverage_order.then(|| {
                    wgpu::RenderPassDepthStencilAttachment {
                        view: &surf
                            .coverage_depth
                            .as_ref()
                            .expect("coverage depth allocated")
                            .view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(0.0),
                            store: wgpu::StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }
                }),
                timestamp_writes,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let format_i = format_slot(texture.format());
            // `view`/`texture` can borrow `surf.projective` (a projected
            // pass target); the loop's projective draws need
            // `surf.projective` mutably, so the native op, the reopened
            // pass and demand pipeline creation use these owned handles
            // and copies instead.
            let target_format = texture.format();
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let target_size = (texture.width(), texture.height());
            let simple_partial_phase = if pass.has_analytic_path {
                CoveragePhase::PartialAnalytic
            } else {
                CoveragePhase::Partial
            };
            let initial_partial_phase = pass.hoisted_waves.first().map_or_else(
                || {
                    if pass
                        .ranges
                        .first()
                        .is_some_and(|r| r.gpu.is_none() && r.variant == ShaderVariant::Shadow)
                    {
                        CoveragePhase::PartialShadow
                    } else {
                        simple_partial_phase
                    }
                },
                |first_wave| {
                    if first_wave.shadow_count > 0 {
                        CoveragePhase::PartialShadow
                    } else {
                        simple_partial_phase
                    }
                },
            );
            let initial_analytic_shadow = pass
                .ranges
                .first()
                .is_some_and(|r| r.variant == ShaderVariant::Shadow);
            let rect_only_pass = (pass.vertex_flags & lower::PASS_GENERAL_SHAPE) == 0;
            if coverage_order {
                let mut gpu_module = false;
                render_pass.set_pipeline(coverage_pipeline(
                    &mut self.coverage_pipelines,
                    &factory,
                    target_format,
                    CoveragePhase::Opaque,
                    gpu_module,
                )?);
                render_pass.set_bind_group(
                    0,
                    &self.bind0,
                    &[(surf.globals_base + u32::try_from(i).unwrap()) * 256],
                );
                let bind = surf
                    .binds1
                    .entry((None, None, None, None))
                    .or_insert_with(|| {
                        stats.bind_groups_created += 1;
                        make_bind1(
                            &self.device,
                            &self.group1,
                            &self.dummy_view,
                            None,
                            None,
                            None,
                            None,
                        )
                    });
                render_pass.set_bind_group(1, &*bind, &[]);
                if pass.hoisted_waves.is_empty() {
                    let mut oi = 0;
                    while oi < pass.ranges.len() {
                        let range = &pass.ranges[oi];
                        if range.gpu.is_some() != gpu_module {
                            gpu_module = range.gpu.is_some();
                            render_pass.set_pipeline(coverage_pipeline(
                                &mut self.coverage_pipelines,
                                &factory,
                                target_format,
                                CoveragePhase::Opaque,
                                gpu_module,
                            )?);
                            stats.pipeline_switches += 1;
                        }
                        if let Some(g) = range.gpu {
                            scissors.draw(&mut render_pass, |raster| {
                                raster.draw_indirect(
                                    self.gpu_cov.draws_buffer(),
                                    gpu_cov::GpuCoverage::draw_base(g)
                                        + u64::from(gpu_cov::ARGS_OPAQUE),
                                );
                            });
                        } else {
                            let start = range.instances.start;
                            let mut end = range.instances.end;
                            while oi + 1 < pass.ranges.len()
                                && pass.ranges[oi + 1].gpu.is_none()
                                && pass.ranges[oi + 1].instances.start == end
                            {
                                oi += 1;
                                end = pass.ranges[oi].instances.end;
                            }
                            let opaque_verts =
                                if pass.vertex_flags & lower::PASS_OPAQUE_POLYGON != 0 {
                                    0..8
                                } else {
                                    0..4
                                };
                            scissors.draw(&mut render_pass, |raster| {
                                raster.draw(
                                    opaque_verts.clone(),
                                    (inst_base + start)..(inst_base + end),
                                );
                            });
                        }
                        stats.draws += raster_draws;
                        oi += 1;
                    }
                } else {
                    let opaque_verts = if pass.vertex_flags & lower::PASS_OPAQUE_POLYGON != 0 {
                        0..8
                    } else {
                        0..4
                    };
                    for wave in &pass.hoisted_waves {
                        if wave.simple_count > 0 {
                            let start = inst_base + wave.inst_start + wave.shadow_count;
                            let end = start + wave.simple_count;
                            scissors.draw(&mut render_pass, |raster| {
                                raster.draw(opaque_verts.clone(), start..end);
                            });
                            stats.draws += raster_draws;
                        }
                    }
                }
                // The polygon tiers draw vertex indices past 8, which
                // the cell-buffer variants read as a GPU-draw join: they
                // run under the plain opaque pipeline.
                if gpu_module {
                    gpu_module = false;
                    render_pass.set_pipeline(coverage_pipeline(
                        &mut self.coverage_pipelines,
                        &factory,
                        target_format,
                        CoveragePhase::Opaque,
                        gpu_module,
                    )?);
                    stats.pipeline_switches += 1;
                }
                for (tier, range) in pass.tier_ranges.iter().enumerate() {
                    if !range.is_empty() {
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw(
                                0..(16u32 << tier),
                                (inst_base + range.start)..(inst_base + range.end),
                            );
                        });
                        stats.draws += raster_draws;
                    }
                }
                render_pass.set_pipeline(coverage_pipeline(
                    &mut self.coverage_pipelines,
                    &factory,
                    target_format,
                    initial_partial_phase,
                    false,
                )?);
                render_pass
                    .set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                stats.pipeline_switches += 2;
            } else if inline_clear.is_none() {
                if painter_analytic {
                    render_pass.set_pipeline(painter_analytic_pipeline(
                        &mut self.painter_analytic_pipelines,
                        &factory,
                        target_format,
                        initial_analytic_shadow,
                        rect_only_pass,
                    )?);
                } else if rect_only_pass && !replayable {
                    render_pass.set_pipeline(painter_rect_pipeline(
                        &mut self.painter_rect_pipelines,
                        &factory,
                        target_format,
                    )?);
                } else {
                    render_pass.set_pipeline(core_pipeline(
                        &mut self.pipelines,
                        &factory,
                        target_format,
                        false,
                        ShaderVariant::Simple,
                    )?);
                }
            }
            // Region-targeted passes cover only their region; the surface
            // pass the whole target. `in.device` stays in true device
            // space via the per-pass Globals origin.
            if !matches!(pass.target, Target::Part(_)) {
                render_pass.set_viewport(
                    0.0,
                    0.0,
                    draw_region[2] as f32,
                    draw_region[3] as f32,
                    0.0,
                    1.0,
                );
                render_pass.set_scissor_rect(0, 0, draw_region[2], draw_region[3]);
            }
            // The uniform slot written for this pass above (256-byte
            // stride), which matches `surf.frame.passes` ordering.
            let offset = (surf.globals_base + u32::try_from(i).unwrap()) * 256;
            // A direct resolve is the pass's only draw.
            if let Some(draw) = resolve_draw.as_ref().filter(|draw| draw.staged.is_none()) {
                resolve::draw(
                    &mut render_pass,
                    &draw.pipeline,
                    &draw.bind,
                    offset,
                    (pass.region[2], pass.region[3]),
                );
            }
            render_pass.set_bind_group(0, &self.bind0, &[offset]);
            if let Some(clear_instance) = inline_clear {
                let clear_bind1 =
                    surf.binds1
                        .entry((None, None, None, None))
                        .or_insert_with(|| {
                            stats.bind_groups_created += 1;
                            make_bind1(
                                &self.device,
                                &self.group1,
                                &self.dummy_view,
                                None,
                                None,
                                None,
                                None,
                            )
                        });
                render_pass.set_pipeline(core_pipeline(
                    &mut self.pipelines,
                    &factory,
                    target_format,
                    true,
                    ShaderVariant::Simple,
                )?);
                render_pass.set_bind_group(1, &*clear_bind1, &[]);
                scissors.draw(&mut render_pass, |raster| {
                    raster.draw(
                        0..6,
                        (inst_base + clear_instance)..(inst_base + clear_instance + 1),
                    );
                });
                stats.draws += raster_draws;
                stats.pipeline_switches += 1;
            }
            // External ranges bind a slot's group-1 over the external
            // pipeline; an engine range after one must rebind its pipeline.
            let mut pipeline = if coverage_order {
                Bound::Coverage(initial_partial_phase, false)
            } else if inline_clear.is_some() {
                Bound::Engine(PipelineKind::Replace, ShaderVariant::Simple)
            } else if painter_analytic {
                Bound::PainterAnalytic(initial_analytic_shadow, rect_only_pass)
            } else if rect_only_pass && !replayable {
                Bound::PainterRect
            } else {
                Bound::Engine(PipelineKind::SrcOver, ShaderVariant::Simple)
            };
            // Track the currently bound group-1 key so consecutive coverage
            // ranges sharing `(None, None, None, None)` skip redundant
            // HashMap lookups and `set_bind_group(1)` calls.
            let mut bound_bind1 = if (coverage_order || inline_clear.is_some())
                && resolve_draw
                    .as_ref()
                    .is_none_or(|draw| draw.staged.is_some())
            {
                Some((None, None, None, None))
            } else {
                None
            };
            let backdrop_slot = scratch_backdrop.then(|| format_slot(target_format));
            if replayable {
                let bind1 = surf
                    .binds1
                    .entry((None, None, None, None))
                    .or_insert_with(|| {
                        stats.bind_groups_created += 1;
                        make_bind1(
                            &self.device,
                            &self.group1,
                            &self.dummy_view,
                            None,
                            None,
                            None,
                            None,
                        )
                    });
                let replays = surf.painter_replays.entry(i).or_default();
                let hit = replays.iter().position(|replay| {
                    replay.bind0 == self.bind0
                        && replay.bind1 == *bind1
                        && replay.offset == offset
                        && replay.base == inst_base
                        && replay.format == target_format
                        && replay.ranges.len() == pass.ranges.len()
                        && replay.ranges.iter().zip(&pass.ranges).all(
                            |((variant, instances), range)| {
                                *variant == range.variant && *instances == range.instances
                            },
                        )
                });
                let replay_index = if let Some(index) = hit {
                    index
                } else {
                    for range in &pass.ranges {
                        core_pipeline(
                            &mut self.pipelines,
                            &factory,
                            target_format,
                            false,
                            range.variant,
                        )?;
                    }
                    let mut bundle = self.device.create_render_bundle_encoder(
                        &wgpu::RenderBundleEncoderDescriptor {
                            label: Some("retained painter"),
                            color_formats: &[Some(target_format)],
                            depth_stencil: None,
                            sample_count: 1,
                            multiview: None,
                        },
                    );
                    bundle.set_bind_group(0, &self.bind0, &[offset]);
                    bundle.set_bind_group(1, &*bind1, &[]);
                    let mut variant = None;
                    for range in &pass.ranges {
                        if variant != Some(range.variant) {
                            bundle.set_pipeline(
                                self.pipelines[format_i][0][variant_index(range.variant)]
                                    .as_ref()
                                    .expect("painter pipeline prepared"),
                            );
                            variant = Some(range.variant);
                        }
                        bundle.draw(
                            0..6,
                            (inst_base + range.instances.start)..(inst_base + range.instances.end),
                        );
                    }
                    let entry = PainterReplay {
                        bind0: self.bind0.clone(),
                        bind1: bind1.clone(),
                        offset,
                        base: inst_base,
                        format: target_format,
                        ranges: pass
                            .ranges
                            .iter()
                            .map(|range| (range.variant, range.instances.clone()))
                            .collect(),
                        bundle: bundle.finish(&wgpu::RenderBundleDescriptor {
                            label: Some("retained painter"),
                        }),
                    };
                    if let Some(slot) = replays.iter().position(|r| r.bind0 == self.bind0) {
                        replays[slot] = entry;
                        slot
                    } else {
                        #[cfg(not(target_arch = "wasm32"))]
                        let max_slots = upload::DIRECT_SLOTS;
                        #[cfg(target_arch = "wasm32")]
                        let max_slots = 1;
                        if replays.len() >= max_slots {
                            replays.remove(0);
                        }
                        replays.push(entry);
                        replays.len() - 1
                    }
                };
                scissors.draw(&mut render_pass, |raster| {
                    raster.execute_bundles([&replays[replay_index].bundle]);
                });
                stats.draws += u32::try_from(pass.ranges.len())
                    .expect("draw ranges fit the instance limit")
                    * raster_draws;
                stats.pipeline_switches += u32::try_from(
                    pass.ranges
                        .windows(2)
                        .filter(|pair| pair[0].variant != pair[1].variant)
                        .count(),
                )
                .expect("pipeline switches fit the instance limit")
                    + 1;
            }
            let mut ri = if replayable {
                pass.ranges.len()
            } else if coverage_order && !pass.hoisted_waves.is_empty() {
                if bound_bind1 != Some((None, None, None, None)) {
                    let bind = surf
                        .binds1
                        .entry((None, None, None, None))
                        .or_insert_with(|| {
                            stats.bind_groups_created += 1;
                            make_bind1(
                                &self.device,
                                &self.group1,
                                &self.dummy_view,
                                None,
                                None,
                                None,
                                None,
                            )
                        });
                    render_pass.set_bind_group(1, &*bind, &[]);
                }
                let analytic_verts = if pass.vertex_flags & lower::PASS_OUTSET_HULL != 0 {
                    0..8
                } else {
                    0..4
                };
                let mut current_phase = initial_partial_phase;
                for wave in &pass.hoisted_waves {
                    if wave.shadow_count > 0 {
                        if current_phase != CoveragePhase::PartialShadow {
                            render_pass.set_pipeline(coverage_pipeline(
                                &mut self.coverage_pipelines,
                                &factory,
                                target_format,
                                CoveragePhase::PartialShadow,
                                false,
                            )?);
                            stats.pipeline_switches += 1;
                            current_phase = CoveragePhase::PartialShadow;
                        }
                        let start = inst_base + wave.inst_start;
                        let end = start + wave.shadow_count;
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw(0..4, start..end);
                        });
                        stats.draws += raster_draws;
                    }
                    if wave.simple_count > 0 {
                        if current_phase != simple_partial_phase {
                            render_pass.set_pipeline(coverage_pipeline(
                                &mut self.coverage_pipelines,
                                &factory,
                                target_format,
                                simple_partial_phase,
                                false,
                            )?);
                            stats.pipeline_switches += 1;
                            current_phase = simple_partial_phase;
                        }
                        let start = inst_base + wave.inst_start + wave.shadow_count;
                        let end = start + wave.simple_count;
                        if matches!(simple_partial_phase, CoveragePhase::PartialAnalytic) {
                            scissors.draw(&mut render_pass, |raster| {
                                raster.draw(analytic_verts.clone(), start..end);
                            });
                        } else {
                            scissors.draw(&mut render_pass, |raster| {
                                raster.draw_indexed(0..6, 0, start..end);
                            });
                        }
                        stats.draws += raster_draws;
                    }
                }
                pass.ranges.len()
            } else {
                0
            };
            while ri < pass.ranges.len() {
                let range = &pass.ranges[ri];
                stats.draws += raster_draws;
                if let PipelineKind::Projective { replace, affine } = range.pipeline {
                    let pipes = self
                        .projective
                        .as_ref()
                        .expect("projective pipelines are built before encoding");
                    if pipeline != Bound::Projective(replace, affine) {
                        pipeline = Bound::Projective(replace, affine);
                        stats.pipeline_switches += 1;
                        render_pass.set_pipeline(pipes.composite(format_i, replace, affine));
                    }
                    let Some(Source::Projected(key)) = range.source else {
                        unreachable!("a projective range samples a local image")
                    };
                    let backdrop = backdrop_slot
                        .map(|slot| &surf.backdrop[slot].as_ref().expect("grown above").view);
                    let mask = range.mask.map(|k| {
                        self.atlas
                            .mask_texture_view(k)
                            .expect("mask texture stored before encode")
                    });
                    let entry = projective_entry_mut(&mut surf.projective, key);
                    let bind = entry.bind(
                        &self.device,
                        pipes,
                        (backdrop_slot, backdrop),
                        (range.mask, mask),
                        (surf.bind_gen, mask_gen),
                        &self.dummy_view,
                    );
                    render_pass.set_bind_group(1, bind, &[]);
                    bound_bind1 = None;
                    scissors.draw(&mut render_pass, |raster| {
                        raster.draw(
                            0..6,
                            (inst_base + range.instances.start)..(inst_base + range.instances.end),
                        );
                    });
                    ri += 1;
                    continue;
                }
                // A `Planes`/`ExternalFormat` generation draws in the Vulkan
                // native operation: end the wgpu pass, record the native
                // composition into the same target, then reopen the wgpu
                // pass with a Load (#166). `Rgb` generations stay on the
                // ordinary external path below.
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if let Some(lower::ImageSource::Content(id)) = &range.image
                    && self.native.is_some()
                    && self
                        .producers
                        .get(id)
                        .and_then(gpu_content::Producer::current)
                        .and_then(|slot| slot.native_frame())
                        .is_some()
                {
                    drop(render_pass);
                    let mut draws = Vec::new();
                    let mut end = ri;
                    while end < pass.ranges.len() {
                        let Some(lower::ImageSource::Content(pid)) = &pass.ranges[end].image else {
                            break;
                        };
                        let Some(frame) = self
                            .producers
                            .get(pid)
                            .and_then(gpu_content::Producer::current)
                            .and_then(|slot| slot.native_frame())
                        else {
                            break;
                        };
                        let slot = self
                            .producers
                            .get(pid)
                            .and_then(gpu_content::Producer::current)
                            .expect("slot checked");
                        draws.push(external::vulkan::OpDraw {
                            generation: frame.generation.clone(),
                            first_instance: inst_base + pass.ranges[end].instances.start,
                            instance_count: pass.ranges[end].instances.end
                                - pass.ranges[end].instances.start,
                            mask: pass.ranges[end].mask.map(|key| {
                                raw_vk_view(
                                    self.atlas
                                        .mask_texture_view(key)
                                        .expect("mask texture stored before encode"),
                                )
                            }),
                            mask_gen: self.atlas.mask_texture_generation(),
                            params: raw_vk_buffer(slot.params_buffer()),
                        });
                        end += 1;
                    }
                    stats.draws +=
                        u32::try_from(draws.len() - 1).unwrap_or(u32::MAX) * raster_draws;
                    stats.passes += 1;
                    let vk_format = hal_adapter
                        .as_ref()
                        .expect("native run implies vulkan")
                        .texture_format_as_raw(target_format);
                    let buf_gen = self.direct_uploads.as_ref().map_or(
                        self.frame_tables_gen,
                        upload::DirectUploads::active_buffer_gen,
                    );
                    let native = self.native.as_mut().expect("checked");
                    let set0 = native
                        .set0_set(
                            buf_gen,
                            self.atlas.generation(),
                            raw_vk_buffer(&self.globals),
                            raw_vk_buffer(self.instances.storage_buffer()),
                            raw_vk_buffer(self.stops.storage_buffer()),
                            raw_vk_view(self.atlas.view()),
                        )
                        .map_err(|e| RenderError::Render(e.to_string()))?;
                    buffers.push(split_encoder(&mut encoder, &self.device));
                    let mut op =
                        self.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("external"),
                            });
                    // SAFETY: `op` is a live Vulkan encoder; the
                    // closure's `cb` is recording and every argument
                    // (`target_view`, sets, `native`'s tables) is live.
                    unsafe {
                        op.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                            let hal = hal.expect("vulkan encoder");
                            let cb = hal.raw_handle();
                            native.record(
                                cb,
                                raw_vk_view(view),
                                target_size,
                                vk_format,
                                set0,
                                &draws,
                                offset,
                                surf.bind_gen,
                                &scissors,
                            )
                        })
                    }
                    .map_err(|e| RenderError::Render(e.to_string()))?;
                    buffers.push(op.finish());
                    // The end sample belongs on the LAST reopened segment:
                    // a pass with a later native op still coming must not
                    // write it here.
                    let more_native = pass.ranges[end..].iter().any(|range| {
                        matches!(&range.image, Some(lower::ImageSource::Content(id))
                            if self
                                .producers
                                .get(id)
                                .and_then(gpu_content::Producer::current)
                                .and_then(|slot| slot.native_frame())
                                .is_some())
                    });
                    let reopen_writes =
                        self.query_set
                            .as_ref()
                            .map(|qs| wgpu::RenderPassTimestampWrites {
                                query_set: qs,
                                beginning_of_pass_write_index: None,
                                end_of_pass_write_index: (!more_native)
                                    .then_some(self.query_base + 2 * pass_index + 1),
                            });
                    render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: reopen_writes,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    render_pass.set_pipeline(core_pipeline(
                        &mut self.pipelines,
                        &factory,
                        target_format,
                        false,
                        ShaderVariant::Simple,
                    )?);
                    if !matches!(pass.target, Target::Part(_)) {
                        render_pass.set_viewport(
                            0.0,
                            0.0,
                            pass.region[2] as f32,
                            pass.region[3] as f32,
                            0.0,
                            1.0,
                        );
                        render_pass.set_scissor_rect(0, 0, pass.region[2], pass.region[3]);
                    }
                    render_pass.set_bind_group(0, &self.bind0, &[offset]);
                    pipeline = Bound::Engine(PipelineKind::SrcOver, ShaderVariant::Simple);
                    bound_bind1 = None;
                    ri = end;
                    continue;
                }
                if let Some(lower::ImageSource::Content(id)) = &range.image {
                    // The binding draws nothing while its producer has
                    // no current frame — a submitted frame that has not
                    // landed, or a render the full ring skipped.
                    let Some(slot) = self
                        .producers
                        .get_mut(id)
                        .and_then(gpu_content::Producer::current_mut)
                    else {
                        ri += 1;
                        continue;
                    };
                    if pipeline != Bound::External {
                        pipeline = Bound::External;
                        stats.pipeline_switches += 1;
                        let Some(pipe) = &self.external_pipes[format_i] else {
                            return Err(RenderError::Render("external pipeline unbuilt".into()));
                        };
                        render_pass.set_pipeline(pipe);
                    }
                    let Some(ext_layout) = &self.ext_layout else {
                        return Err(RenderError::Render("external layout unbuilt".into()));
                    };
                    let bind = slot.bind(
                        &self.device,
                        ext_layout,
                        external::MaskBinding {
                            key: range.mask,
                            view: range.mask.map(|key| {
                                self.atlas
                                    .mask_texture_view(key)
                                    .expect("mask texture stored before encode")
                            }),
                            generation: self.atlas.mask_texture_generation(),
                        },
                        &self.dummy_view,
                        &self.dummy_uint_view,
                    );
                    render_pass.set_bind_group(1, bind, &[]);
                    bound_bind1 = None;
                    scissors.draw(&mut render_pass, |raster| {
                        raster.draw(
                            0..6,
                            (inst_base + range.instances.start)..(inst_base + range.instances.end),
                        );
                    });
                    ri += 1;
                    continue;
                }
                // `backdrop_sample_blur` is defined only on a Gaussian
                // pyramid: a shader calling it composited over a Box
                // group is an invalid combination, never a silent
                // different read.
                if let PipelineKind::Effect { id, .. } = range.pipeline
                    && let Some(Source::Backdrop { group, .. }) = range.source
                    && self
                        .backdrop_shaders
                        .get(&id)
                        .is_some_and(|entry| entry.samples_blur)
                    && surf.backdrop_groups[&group].spec.capture_pyramid()
                        == cherenkov::CapturePyramid::Box
                {
                    return Err(RenderError::Render(format!(
                        "backdrop shader {id} calls backdrop_sample_blur on backdrop group \
                         {group}, whose capture pyramid is Box; the function is defined only \
                         on a Gaussian pyramid"
                    )));
                }
                let want = if coverage_order {
                    let gpu = range.gpu.is_some();
                    let phase = if gpu {
                        CoveragePhase::Partial
                    } else if range.variant == ShaderVariant::Shadow {
                        CoveragePhase::PartialShadow
                    } else {
                        simple_partial_phase
                    };
                    Bound::Coverage(phase, gpu)
                } else if painter_analytic {
                    Bound::PainterAnalytic(range.variant == ShaderVariant::Shadow, rect_only_pass)
                } else if rect_only_pass
                    && range.pipeline == PipelineKind::SrcOver
                    && range.module() == ShaderVariant::Simple
                {
                    Bound::PainterRect
                } else {
                    Bound::Engine(range.pipeline, range.module())
                };
                if want != pipeline {
                    pipeline = want;
                    stats.pipeline_switches += 1;
                    let pipe = match pipeline {
                        Bound::Coverage(phase, gpu) => coverage_pipeline(
                            &mut self.coverage_pipelines,
                            &factory,
                            target_format,
                            phase,
                            gpu,
                        )?,
                        Bound::PainterAnalytic(has_shadow, rect_only) => painter_analytic_pipeline(
                            &mut self.painter_analytic_pipelines,
                            &factory,
                            target_format,
                            has_shadow,
                            rect_only,
                        )?,
                        Bound::PainterRect => painter_rect_pipeline(
                            &mut self.painter_rect_pipelines,
                            &factory,
                            target_format,
                        )?,
                        Bound::External | Bound::Projective(_, _) => {
                            unreachable!("a range here wants an engine or coverage pipeline")
                        }
                        Bound::Engine(kind, variant) => match kind {
                            PipelineKind::Effect { id, replace } => {
                                let entry =
                                    self.backdrop_shaders.get_mut(&id).ok_or_else(|| {
                                        RenderError::Render(format!(
                                            "backdrop shader {id} is not registered"
                                        ))
                                    })?;
                                let union = variant == ShaderVariant::Union;
                                let replace_i = usize::from(replace);
                                let missing = if union {
                                    entry.union[replace_i][format_i].is_none()
                                } else {
                                    entry.plain[replace_i][format_i].is_none()
                                };
                                if missing {
                                    // A union-shaped or replace pipeline builds
                                    // at its first use — wasm fills them ahead
                                    // of encode in `prepare_lazy_pipelines`.
                                    #[cfg(not(target_arch = "wasm32"))]
                                    {
                                        let module = if union {
                                            &*entry.union_module.get_or_insert_with(|| {
                                                self.device.create_shader_module(
                                                    wgpu::ShaderModuleDescriptor {
                                                        label: Some("backdrop effect (union)"),
                                                        source: wgpu::ShaderSource::Wgsl(
                                                            (&*entry.union_source).into(),
                                                        ),
                                                    },
                                                )
                                            })
                                        } else {
                                            &entry.plain_module
                                        };
                                        let built = create_pipeline(
                                            &self.device,
                                            &self.config,
                                            &self.pipeline_layout,
                                            self.pipeline_cache.handle.as_ref(),
                                            &shaders::wgsl_painter_program(module),
                                            target_format,
                                            CoveragePass::Painter(replace),
                                        )
                                        .map_err(|e| {
                                            RenderError::Render(format!(
                                                "backdrop shader {id}: {e}"
                                            ))
                                        })?;
                                        let cells = if union {
                                            &mut entry.union
                                        } else {
                                            &mut entry.plain
                                        };
                                        cells[replace_i][format_i] = Some(built);
                                    }
                                    #[cfg(target_arch = "wasm32")]
                                    return Err(RenderError::Render(format!(
                                        "backdrop shader {id}'s pipeline was not prepared"
                                    )));
                                }
                                let cells = if union { &entry.union } else { &entry.plain };
                                cells[replace_i][format_i]
                                    .as_ref()
                                    .expect("the effect pipeline is built")
                            }
                            PipelineKind::ContentEffect { id, replace } => {
                                let entry = self.content_shaders.get_mut(&id).ok_or_else(|| {
                                    RenderError::Render(format!(
                                        "content shader {id} is not registered"
                                    ))
                                })?;
                                let replace_i = usize::from(replace);
                                if entry.pipelines[replace_i][format_i].is_none() {
                                    #[cfg(not(target_arch = "wasm32"))]
                                    {
                                        let built = create_pipeline(
                                            &self.device,
                                            &self.config,
                                            &self.pipeline_layout,
                                            self.pipeline_cache.handle.as_ref(),
                                            &shaders::wgsl_painter_program(&entry.module),
                                            target_format,
                                            CoveragePass::Painter(replace),
                                        )
                                        .map_err(|e| {
                                            RenderError::Render(format!("content shader {id}: {e}"))
                                        })?;
                                        entry.pipelines[replace_i][format_i] = Some(built);
                                    }
                                    #[cfg(target_arch = "wasm32")]
                                    return Err(RenderError::Render(format!(
                                        "content shader {id}'s pipeline was not prepared"
                                    )));
                                }
                                entry.pipelines[replace_i][format_i]
                                    .as_ref()
                                    .expect("the content effect pipeline is built")
                            }
                            kind => core_pipeline(
                                &mut self.pipelines,
                                &factory,
                                target_format,
                                kind == PipelineKind::Replace,
                                variant,
                            )?,
                        },
                    };
                    render_pass.set_pipeline(pipe);
                }
                let source = range.source.map(|source| match source {
                    Source::Scratch(depth) => {
                        Source::Scratch(surf.composition.scratch_slot(i, Target::Scratch(depth)))
                    }
                    other => other,
                });
                let key = (source, backdrop_slot, range.image.clone(), range.mask);
                if bound_bind1.as_ref() != Some(&key) {
                    if key == (None, None, None, None) {
                        let bind = surf.default_bind1.get_or_insert_with(|| {
                            stats.bind_groups_created += 1;
                            make_bind1(
                                &self.device,
                                &self.group1,
                                &self.dummy_view,
                                None,
                                None,
                                None,
                                None,
                            )
                        });
                        render_pass.set_bind_group(1, &*bind, &[]);
                    } else {
                        let bind = match surf.binds1.entry(key.clone()) {
                            std::collections::hash_map::Entry::Occupied(e) => &*e.into_mut(),
                            std::collections::hash_map::Entry::Vacant(e) => {
                                stats.bind_groups_created += 1;
                                let backdrop = backdrop_slot
                                    .and_then(|slot| surf.backdrop[slot].as_ref().map(|b| &b.view));
                                &*e.insert(make_bind1(
                                    &self.device,
                                    &self.group1,
                                    &self.dummy_view,
                                    source.map(|s| match s {
                                        Source::Scratch(i) => &surf.scratch[&i].view,
                                        Source::Backdrop { group, region } => {
                                            surf.backdrop_groups[&group].captures[region as usize]
                                                .sample_view()
                                        }
                                        Source::Projected(_) => {
                                            unreachable!(
                                                "local images draw with the projective pipeline"
                                            )
                                        }
                                        Source::Producer(pid) => self.producers[&pid]
                                            .current()
                                            .and_then(external::Slot::rgb_view)
                                            .expect("direct producer has an RGB ring view"),
                                    }),
                                    backdrop,
                                    range.image.as_ref().map(|image| {
                                        image_view(
                                            image,
                                            &self.images,
                                            &self.bitmaps,
                                            &surf.shader_textures,
                                        )
                                    }),
                                    range.mask.map(|k| {
                                        self.atlas
                                            .mask_texture_view(k)
                                            .expect("mask texture stored before encode")
                                    }),
                                ))
                            }
                        };
                        render_pass.set_bind_group(1, bind, &[]);
                    }
                    bound_bind1 = Some(key);
                }
                if let Some(g) = range.gpu {
                    if coverage_order {
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw_indexed_indirect(
                                self.gpu_cov.draws_buffer(),
                                gpu_cov::GpuCoverage::draw_base(g)
                                    + u64::from(gpu_cov::ARGS_PARTIAL),
                            );
                        });
                    } else {
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw_indirect(
                                self.gpu_cov.draws_buffer(),
                                gpu_cov::GpuCoverage::draw_base(g)
                                    + u64::from(gpu_cov::ARGS_NORMAL),
                            );
                        });
                    }
                } else if coverage_order {
                    let variant = range.variant;
                    let start = range.instances.start;
                    let mut end = range.instances.end;
                    while ri + 1 < pass.ranges.len()
                        && pass.ranges[ri + 1].gpu.is_none()
                        && pass.ranges[ri + 1].variant == variant
                        && pass.ranges[ri + 1].instances.start == end
                    {
                        ri += 1;
                        end = pass.ranges[ri].instances.end;
                    }
                    if variant == ShaderVariant::Shadow {
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw(0..4, (inst_base + start)..(inst_base + end));
                        });
                    } else if matches!(simple_partial_phase, CoveragePhase::PartialAnalytic) {
                        let analytic_verts = if pass.vertex_flags & lower::PASS_OUTSET_HULL != 0 {
                            0..8
                        } else {
                            0..4
                        };
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw(
                                analytic_verts.clone(),
                                (inst_base + start)..(inst_base + end),
                            );
                        });
                    } else {
                        // Four vertex shader runs per quad, but the indices
                        // submit the painter path's exact ordered triangles —
                        // required for bit-identical rasterization.
                        scissors.draw(&mut render_pass, |raster| {
                            raster.draw_indexed(0..6, 0, (inst_base + start)..(inst_base + end));
                        });
                    }
                } else if painter_analytic {
                    let variant = range.variant;
                    let start = range.instances.start;
                    let mut end = range.instances.end;
                    while ri + 1 < pass.ranges.len()
                        && pass.ranges[ri + 1].variant == variant
                        && pass.ranges[ri + 1].instances.start == end
                    {
                        ri += 1;
                        end = pass.ranges[ri].instances.end;
                    }
                    let analytic_verts = if variant == ShaderVariant::Shadow
                        || (pass.vertex_flags & lower::PASS_OUTSET_HULL) == 0
                    {
                        0..4
                    } else {
                        0..8
                    };
                    scissors.draw(&mut render_pass, |raster| {
                        raster.draw(
                            analytic_verts.clone(),
                            (inst_base + start)..(inst_base + end),
                        );
                    });
                } else {
                    scissors.draw(&mut render_pass, |raster| {
                        raster.draw(
                            0..6,
                            (inst_base + range.instances.start)..(inst_base + range.instances.end),
                        );
                    });
                }
                ri += 1;
            }
            drop(render_pass);
            // A staged resolve runs once the looked-through composites
            // from the painted levels landed.
            if let Some(ResolveDraw {
                pipeline,
                bind,
                staged: Some((capture, size)),
            }) = &resolve_draw
            {
                let mut resolve_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("backdrop resolve"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: capture,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                let offset = (surf.globals_base + u32::try_from(i).unwrap()) * 256;
                resolve::draw(&mut resolve_pass, pipeline, bind, offset, *size);
                drop(resolve_pass);
                stats.passes += 1;
            }
            if let Some((_, parameters)) = surf.frame.shadows.iter().find(|(pass, _)| *pass == i) {
                let Target::Scratch(depth) = pass.target else {
                    unreachable!("shadow captures scratch")
                };
                // First shadow of the engine's life builds the blur
                // pipeline here (#170).
                stats.passes += self
                    .shadow_blur
                    .get_or_insert_with(|| {
                        shadow::Blur::new(
                            &self.device,
                            self.shader_delivery,
                            self.scratch_format,
                            &self.pipeline_cache,
                        )
                    })
                    .apply(
                        &self.device,
                        &self.queue,
                        &mut encoder,
                        &surf.scratch[&surf.composition.scratch_slot(i, Target::Scratch(depth))],
                        (pass.region[2], pass.region[3]),
                        lower::shadow_support(&surf.frame, i),
                        *parameters,
                    )?;
            }
            if let Some((_, filter)) = surf.frame.filters.iter().find(|(pass, _)| *pass == i) {
                let capture = match pass.target {
                    Target::Scratch(_) => {
                        &surf.scratch[&surf.composition.scratch_slot(i, pass.target)]
                    }
                    Target::Backdrop { group, region } => {
                        &surf.backdrop_groups[&group].captures[region as usize].target
                    }
                    Target::Part(_) | Target::Projected(_) | Target::Plane(_) => {
                        return Err(RenderError::Render(format!(
                            "filter {filter:?} registered on a surface pass"
                        )));
                    }
                };
                // A filter works in the linear working space: over an
                // sRGB-encoded scope its input is decoded and its output
                // encoded back. A backdrop group's chain runs in the
                // group's working space, the space its capture stores.
                let scope_encoded = pass.space == cherenkov::BlendSpace::SrgbEncoded
                    && !matches!(pass.target, Target::Backdrop { .. });
                let convert = scope_encoded.then(|| {
                    self.space_convert.get_or_insert_with(|| {
                        space_convert::Pipelines::new(
                            &self.device,
                            self.shader_delivery,
                            self.pipeline_cache.clone(),
                        )
                    })
                });
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "filter transforms are f32 on the GPU"
                )]
                let transform = surf.frame.filter_transform(i).map_or(
                    filtrate_core::IDENTITY_AFFINE,
                    |layer_transform| {
                        let local_to_input = kurbo::Affine::translate((
                            -f64::from(pass.region[0]),
                            -f64::from(pass.region[1]),
                        )) * layer_transform;
                        local_to_input.as_coeffs().map(|c| c as f32)
                    },
                );
                match filters.apply(
                    *filter,
                    &self.device,
                    &self.queue,
                    filter_pipelines,
                    filter::Scope {
                        #[cfg(not(target_arch = "wasm32"))]
                        cache: &self.pipeline_cache,
                        target: capture,
                        size: (pass.region[2], pass.region[3]),
                        length_scale: surf.display.scale as f32,
                        transform,
                        encoded: convert,
                    },
                    timing,
                    &mut encoder,
                )? {
                    filter::ApplyOutcome::Applied => {
                        stats.filters_applied +=
                            u32::from(matches!(filter, filter::FilterKey::Layer(_)));
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    filter::ApplyOutcome::Pending => {
                        stats.filters_pending += 1;
                    }
                }
            }
            // A levelled group's pyramid: each level reduces the filtered
            // level above by the group's kernel (`CapturePyramid`), the
            // same pass count either way, appended in pass and level
            // order after `write_uploads`' pass slots.
            if let Some(capture) = pass.capture {
                let levels = capture.levels;
                if levels > 1 {
                    let pipelines = self.reduce.get_or_insert_with(|| {
                        reduce::Pipelines::new(
                            &self.device,
                            self.shader_delivery,
                            self.pipeline_cache.clone(),
                        )
                    });
                    let target = &mut surf
                        .backdrop_groups
                        .get_mut(&capture.group)
                        .expect("registered group")
                        .captures[capture.region as usize];
                    let pipeline = pipelines
                        .pipeline(&self.device, target.target.texture.format())
                        .clone();
                    for k in 1..levels {
                        let size = (
                            pass.region[2].div_ceil(1 << k),
                            pass.region[3].div_ceil(1 << k),
                        );
                        let source = if k == 1 {
                            &target.target.view
                        } else {
                            &target.levels[(k - 2) as usize]
                        };
                        let bind = pipelines
                            .bind(
                                &self.device,
                                &mut target.reduces[(k - 1) as usize],
                                &self.globals,
                                source,
                            )
                            .clone();
                        let mut level_pass =
                            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                label: Some("backdrop level"),
                                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                    view: &target.levels[(k - 1) as usize],
                                    resolve_target: None,
                                    ops: wgpu::Operations {
                                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                        store: wgpu::StoreOp::Store,
                                    },
                                    depth_slice: None,
                                })],
                                depth_stencil_attachment: None,
                                timestamp_writes: None,
                                occlusion_query_set: None,
                                multiview_mask: None,
                            });
                        let offset = (surf.globals_base
                            + u32::try_from(surf.frame.passes.len()).unwrap_or(u32::MAX)
                            + reduce_slot)
                            * 256;
                        reduce::draw(&mut level_pass, &pipeline, &bind, offset, size);
                        drop(level_pass);
                        reduce_slot += 1;
                        stats.passes += 1;
                    }
                }
            }
            for (_, key) in surf.frame.mips.iter().filter(|(pass, _)| *pass == i) {
                let pipes = self
                    .projective
                    .as_ref()
                    .expect("projective pipelines are built before encoding");
                let entry = projective_entry(&surf.projective, *key);
                entry.build_mips(&mut encoder, pipes);
                stats.passes += u32::try_from(entry.mips.len()).unwrap_or(u32::MAX);
            }
            stats.passes += 1;
            i += 1;
        }
        if !fast_encoded {
            if stats.passes > 0 {
                #[cfg(all(unix, not(target_vendor = "apple")))]
                {
                    self.atlas.mark_texture_initialized();
                    self.dummy_state = FastPassState::Ready;
                }
            }
            if surf.frame.passes.len() == 1
                && surf.frame.passes[0].target == Target::Part(0)
                && !surf.draw_demand.pass(0).is_empty()
                && surf.frame.external.is_empty()
                && surf.composed.is_empty()
                && surf.realized.is_empty()
                && surf.frame.shadows.is_empty()
                && surf.frame.reduces.is_empty()
                && surf.frame.mips.is_empty()
                && surf.composition.epochs().next().is_none()
                && !surf.promotes
            {
                surf.fast_pass = FastPassState::Ready;
            } else {
                #[cfg(all(unix, not(target_vendor = "apple")))]
                if surf.fast_pass != FastPassState::NeedsInit || part0_rendered {
                    surf.fast_pass = FastPassState::NeedsTransition;
                }
                #[cfg(not(all(unix, not(target_vendor = "apple"))))]
                {
                    surf.fast_pass = FastPassState::NeedsInit;
                }
            }
        }
        // Attribute every analyzed image, including materialized images
        // on targets without a native tile executor.
        if let Some(sink) = self
            .config
            .composition_diag
            .as_ref()
            .filter(|_| surf.composition.is_planned())
        {
            // The attachments the composition plan governs: the surface's
            // parts and the isolation scratches a materialized image
            // needs, against the epochs' memoryless tile slots.
            let part_bytes =
                u64::from(surf.size.0) * u64::from(surf.size.1) * texel_bytes(surf.target.format());
            let parts = u64::try_from(surf.parts.len()).expect("part count fits u64");
            let backed = part_bytes * (1 + parts)
                + surf.scratch.values().map(ScratchTarget::bytes).sum::<u64>();
            // Metal's memoryless attachments have no commitment to
            // query, so Apple reports what they reserve and nothing
            // else; Vulkan asks the driver what it actually spent.
            #[cfg(target_vendor = "apple")]
            let (peak_reserved_bytes, peak_committed_bytes) =
                (surf.tile_targets.memoryless_bytes(), None);
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let (peak_reserved_bytes, peak_committed_bytes) = self
                .tile_mirror
                .ready()
                .filter(|_| tile_frame)
                .map_or((0, None), |mirror| {
                    (mirror.memoryless_bytes(), Some(mirror.committed_bytes()))
                });
            #[cfg(not(unix))]
            let (peak_reserved_bytes, peak_committed_bytes) = (0, None);
            sink.record(composition::frame_report(
                frame.get(),
                id.raw(),
                &surf.frame,
                &surf.composition,
                composition::AttachmentBytes {
                    peak_reserved_bytes,
                    peak_committed_bytes,
                    peak_backed_bytes: backed,
                },
                tile_pipelines,
                surf.draw_demand.output_pixels(&surf.frame),
            ));
        }
        #[cfg(target_vendor = "apple")]
        surf.tile_targets.finish_frame();
        // The epoch's attachments and descriptor pools are released
        // against this surface's own submission: `finish_frame` retires
        // the sizes the frame did not bind, and the flag `end_frame`
        // hands back lets a later frame recycle the pools once the
        // queue reports this submission complete (#2191).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let tile_idle = self
            .tile_mirror
            .ready_mut()
            .filter(|_| tile_frame)
            .and_then(|mirror| {
                mirror.finish_frame();
                mirror.end_frame()
            });
        // Producer sync: each external frame's `wait` event becomes a
        // raw Metal command buffer committed ahead of the frame's, so the
        // GPU blocks in-queue — no CPU wait and no copy. Commit order on
        // the queue orders the wait before wgpu's own command buffer.
        #[cfg(target_vendor = "apple")]
        {
            use objc2_metal::{MTLCommandBuffer as _, MTLCommandQueue as _};
            for id in &surf.frame.external {
                let Some(crate::interop::FrameSync::Metal { event, value }) = self
                    .producers
                    .get(id)
                    .and_then(gpu_content::Producer::current)
                    .and_then(|slot| slot.frame.wait.as_ref())
                else {
                    continue;
                };
                // SAFETY: `self.queue` is the engine's own queue; Metal
                // is asserted on the next line.
                let hal_queue = unsafe { self.queue.as_hal::<wgpu::hal::metal::Api>() }
                    .expect("the engine queue is Metal");
                let buffer = hal_queue
                    .as_raw()
                    .commandBuffer()
                    .expect("Metal command buffer");
                buffer.encodeWaitForEvent_value(event.as_ref(), *value);
                buffer.commit();
            }
        }
        // Retired generations' release barriers join this encoder; their
        // signal semaphores and the staged producer waits register on the
        // queue immediately before the consuming submission, under the
        // submit guard (#166).
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(native) = self.native.as_mut() {
            let releases = external::vulkan::drain_releases(native);
            if !releases.is_empty() {
                buffers.push(split_encoder(&mut encoder, &self.device));
                let mut release_cb =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("release"),
                        });
                // SAFETY: `release_cb` is a live Vulkan encoder; its `cb`
                // is recording while the release barriers are encoded.
                unsafe {
                    release_cb.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                        let hal = hal.expect("vulkan encoder");
                        let cb = hal.raw_handle();
                        for release in &releases {
                            release.encode_barrier(&native.shared, cb);
                        }
                    });
                }
                buffers.push(release_cb.finish());
                native.releases = releases;
            }
        }
        // Collect Apple external-frame release handles sampled in this
        // submission so they remain held until the GPU finishes reading their
        // planes (#2180).
        #[cfg(target_vendor = "apple")]
        let apple_releases: Vec<crate::interop::FrameRelease> = surf
            .frame
            .external
            .iter()
            .filter_map(|id| {
                self.producers
                    .get(id)
                    .and_then(gpu_content::Producer::current)
                    .and_then(|slot| slot.frame.release.clone())
            })
            .collect();
        #[cfg(target_vendor = "apple")]
        let apple_release_signal = if apple_releases.is_empty() {
            None
        } else {
            use objc2_metal::MTLDevice as _;
            let event = if let Some(event) = &self.apple_release_event {
                event.0.clone()
            } else {
                // SAFETY: `self.device` is a Metal device on Apple targets;
                // the HAL guard drops immediately after creating the event.
                let event = unsafe { self.device.as_hal::<wgpu::hal::metal::Api>() }
                    .expect("the engine device is Metal")
                    .raw_device()
                    .newSharedEvent()
                    .ok_or_else(|| {
                        RenderError::Render("Metal refused an external-frame release event".into())
                    })?;
                self.apple_release_event = Some(SharedReleaseEvent(event.clone()));
                event
            };
            self.apple_release_value += 1;
            Some((event, self.apple_release_value, apple_releases))
        };
        if surf.frame.instances.is_direct() && surf.frame.instances.was_direct_read() {
            surf.direct_instance_hint = 0;
            surf.direct_reserve_floor = 0;
            surf.direct_read_backoff = if surf.direct_read_backoff == 0 {
                16
            } else {
                surf.direct_read_backoff.saturating_mul(2)
            };
            surf.direct_read_cooldown = surf.direct_read_backoff;
        }
        surf.frame.instances.detach_direct();
        surf.frame.compact_glyphs.detach();
        #[cfg(all(unix, not(target_vendor = "apple")))]
        self.atlas.return_inline_copies(inline_atlas_copies);
        let submission = {
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let _submit = self.submit_lock.lock().expect("submit guard");
            #[cfg(target_vendor = "apple")]
            let has_external_sync = apple_release_signal.is_some();
            #[cfg(all(unix, not(target_vendor = "apple")))]
            let has_external_sync = self
                .native
                .as_ref()
                .is_some_and(|native| !native.staged.is_empty() || !native.releases.is_empty());
            #[cfg(not(unix))]
            let has_external_sync = false;
            // When external semaphore/event pokes attach to the frame submit,
            // submit staging copies separately so they do not consume those
            // pokes. Otherwise coalesce staging into the single frame submit
            // to avoid an extra queue submission and GPU queue bubble per frame.
            let mut upload_bundled = upload_inline;
            let upload_submission = if has_external_sync {
                upload_buffer.and_then(|buffer| {
                    let submission = self.queue.submit([buffer]);
                    track_submission(&self.queue, &self.tracker);
                    diag::submit(&self.device, &self.queue, "upload staging");
                    submission
                })
            } else {
                if let Some(buffer) = upload_buffer {
                    buffers.insert(0, buffer);
                    upload_bundled = true;
                }
                None
            };
            #[cfg(target_vendor = "apple")]
            if let Some((event, value, _)) = &apple_release_signal {
                // SAFETY: `self.queue` is a Metal queue; the signal attaches
                // to the last command buffer of `self.queue.submit(buffers)`
                // directly below, after `upload_buffer` has already submitted.
                unsafe {
                    self.queue
                        .as_hal::<wgpu::hal::metal::Api>()
                        .expect("the engine queue is Metal")
                        .add_signal_event(event.clone(), *value);
                }
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(native) = self.native.as_mut()
                && (!native.staged.is_empty() || !native.releases.is_empty())
            {
                let hal_queue =
                    // SAFETY: `self.queue` is the engine's own queue;
                    // Vulkan is asserted by `expect`.
                    unsafe { self.queue.as_hal::<wgpu::hal::vulkan::Api>() }.expect("vulkan queue");
                external::vulkan::submit_waits(native, &hal_queue);
                for release in &native.releases {
                    for (semaphore, value) in release.signals() {
                        hal_queue.add_signal_semaphore(semaphore, value);
                    }
                }
            }
            let finished = encoder.finish();
            let submission = if buffers.is_empty() {
                self.queue.submit([finished])
            } else {
                buffers.push(finished);
                self.queue.submit(buffers)
            };
            #[cfg(target_vendor = "apple")]
            if let Some((event, value, releases)) = apple_release_signal {
                use objc2::runtime::ProtocolObject;
                use objc2_metal::{MTLSharedEvent, MTLSharedEventListener};
                use std::ptr::NonNull;
                objc2::rc::autoreleasepool(|_| {
                    let releases = std::cell::Cell::new(Some(releases));
                    let block = block2::RcBlock::new(
                        move |_: NonNull<ProtocolObject<dyn MTLSharedEvent>>, _: u64| {
                            drop(releases.take());
                        },
                    );
                    // SAFETY: Metal retains `block` until `event` reaches
                    // `value` (including immediately if already signalled),
                    // then drops `releases` on the shared listener queue.
                    unsafe {
                        event.notifyListener_atValue_block(
                            &MTLSharedEventListener::sharedListener(),
                            value,
                            block2::RcBlock::as_ptr(&block),
                        );
                    }
                });
            }
            surf.command_damage.submitted();
            // The coverage prologue this encoder carries has landed:
            // entries it generated are replayable and a pending
            // compaction's copies have executed (water-rs/waterui#3081).
            self.gpu_cov.submitted();
            #[cfg(target_vendor = "apple")]
            if self.gpu_cov.scratch_idle_released()
                && let Some(fast) = self.metal_fast.as_mut()
            {
                fast.release_cov_staging();
            }
            #[cfg(not(target_arch = "wasm32"))]
            let tracked_by_direct = self
                .direct_uploads
                .as_ref()
                .is_some_and(upload::DirectUploads::has_written);
            #[cfg(target_arch = "wasm32")]
            let tracked_by_direct = false;
            if !tracked_by_direct {
                track_submission(&self.queue, &self.tracker);
            }
            // The epoch's descriptor sets were referenced by the
            // command buffers just submitted and by nothing else, so
            // the pools are free to reset the moment the queue reports
            // it done. Nothing waits on this: a later frame takes a
            // fresh set of pools until one is released (#2191).
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(completion) = tile_idle {
                self.queue
                    .on_submitted_work_done(move || completion.complete());
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(native) = self.native.as_mut()
                && !native.staged.is_empty()
            {
                external::vulkan::mark_submitted(native);
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(native) = self.native.as_mut()
                && !native.acquiring.is_empty()
            {
                // The consuming submission is accepted; states promote to
                // `OwnedForRead` when the queue reports it complete.
                let acquired = std::mem::take(&mut native.acquiring);
                self.queue
                    .on_submitted_work_done(move || external::vulkan::mark_owned(acquired));
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(native) = self.native.as_mut() {
                // Bounded-cache evictions are destroyed once every
                // submission that could still reference them completes.
                let destroys = external::vulkan::drain_destroys(native);
                if !destroys.is_empty() {
                    let device = native.shared.vk.device.clone();
                    self.queue.on_submitted_work_done(move || {
                        for item in destroys {
                            // SAFETY: `item` was queued for deferred
                            // destroy and runs once every referencing
                            // submission completed — the contract the
                            // queue callback fires under.
                            unsafe { item.destroy(&device) };
                        }
                    });
                }
            }
            #[cfg(all(unix, not(target_vendor = "apple")))]
            if let Some(native) = self.native.as_mut()
                && !native.releases.is_empty()
            {
                // The release submission is accepted: exportable fences
                // are exported now — while their signal is still pending
                // — and destruction runs when the queue reports the
                // submission complete — never a CPU wait.
                let shared = native.shared.clone();
                let mut releases = std::mem::take(&mut native.releases);
                for release in &mut releases {
                    release.export_fence(&shared);
                    if let Some(flag) = &release.submitted_flag {
                        flag.store(true, std::sync::atomic::Ordering::Release);
                    }
                    if let Some(state) = &release.state {
                        *state.lock().expect("generation state") =
                            external::vulkan::State::ReleaseSubmitted;
                    }
                }
                self.queue.on_submitted_work_done(move || {
                    for release in releases {
                        release.destroy(&shared);
                    }
                });
            }
            let upload_submission = if upload_bundled {
                submission.clone()
            } else {
                upload_submission
            };
            (upload_submission, submission)
        };
        let (upload_submission, submission) = submission;
        if let Some(upload_submission) = upload_submission {
            self.uploads.submitted(upload_submission);
        }
        diag::submit(&self.device, &self.queue, "frame");
        self.frame_submission.clone_from(&submission);
        tracing::trace!(
            surface = ?id,
            passes = surf.frame.passes.len(),
            instances = surf.uploaded_instances,
            ?submission,
            "surface submitted"
        );
        stats.instances += surf.uploaded_instances;
        Ok(())
    }

    /// Waits for a submission's completion — a deadline on GPU progress,
    /// not on the wait itself. Each `wait_timeout` window that elapses is
    /// judged against [`SubmissionTracker`]: any submission retiring inside
    /// the window proves a slow adapter is still draining, so the wait
    /// warns and opens another window; a whole window with zero retirements
    /// is a wedged queue and fails as [`RenderError::Timeout`]. Device loss
    /// still surfaces immediately as [`RenderError::DeviceLost`].
    ///
    /// A timed-out wait abandons a submission that may never retire, and
    /// wgpu destroys a queue only after its work completes: dropping the
    /// queue's last handle waits for idle without a bound. The renderer
    /// therefore leaks one handle on a timeout, which keeps the queue
    /// alive until the process exits, so no later drop of the engine or
    /// of a host's [`SharedDevice`](crate::interop::SharedDevice) clones
    /// can wait on the abandoned submission (water-rs/waterui#3157).
    #[cfg(not(target_arch = "wasm32"))]
    fn wait(
        &self,
        submission: &wgpu::SubmissionIndex,
        what: &'static str,
    ) -> Result<(), RenderError> {
        wait_submission(
            &self.device,
            &self.queue,
            &self.tracker,
            self.wait_timeout,
            submission,
            what,
        )
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn wait(
        &self,
        _submission: Option<wgpu::SubmissionIndex>,
        what: &'static str,
    ) -> Result<(), RenderError> {
        let (tx, rx) = futures_channel::oneshot::channel();
        self.queue.on_submitted_work_done(move || {
            let _ = tx.send(());
        });
        browser_wait(rx, self.wait_timeout, what).await
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn map_read(
        &self,
        slice: wgpu::BufferSlice<'_>,
        _submission: Option<wgpu::SubmissionIndex>,
        what: &'static str,
    ) -> Result<(), RenderError> {
        let (tx, rx) = futures_channel::oneshot::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        browser_wait(rx, self.wait_timeout, what)
            .await?
            .map_err(|error| RenderError::Readback(format!("{what}: {error}")))
    }

    /// Encodes one batched resolve covering all completed `batch` frames into
    /// a single staging buffer and submission.
    #[expect(
        clippy::too_many_lines,
        reason = "coalesces completed timestamp queries into aligned resolve runs"
    )]
    fn resolve_timestamps_batch(&mut self, batch: Vec<PendingQueries>) {
        // Group consecutive slices on the same `QuerySet` with adjacent query
        // ranges so each contiguous run emits one `resolve_query_set` whose
        // destination offset satisfies `QUERY_RESOLVE_BUFFER_ALIGNMENT`.
        struct Run {
            start_slice: usize,
            query_start: u32,
            query_end: u32,
            dst_offset: u32,
        }
        let direct_ts = self
            .device
            .features()
            .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
        let align_u64 = u32::try_from(wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT / 8)
            .expect("query resolve alignment fits u32");
        let mut runs: Vec<Run> = Vec::with_capacity(batch.len());
        let mut slice_offsets: Vec<u32> = Vec::with_capacity(batch.len());
        let mut total_queries = 0u32;
        for (idx, pending) in batch.iter().enumerate() {
            if pending.count == 0 {
                slice_offsets.push(total_queries);
                continue;
            }
            let can_coalesce = direct_ts
                && runs.last().is_some_and(|run| {
                    batch[run.start_slice].query_set == pending.query_set
                        && run.query_end == pending.base
                });
            if can_coalesce {
                let run = runs.last_mut().expect("checked above");
                let dst = run.dst_offset + (pending.base - run.query_start);
                slice_offsets.push(dst);
                run.query_end = pending.base + pending.count;
                total_queries = total_queries.max(dst + pending.count);
            } else {
                let dst = if direct_ts {
                    total_queries.next_multiple_of(align_u64)
                } else {
                    total_queries
                };
                slice_offsets.push(dst);
                runs.push(Run {
                    start_slice: idx,
                    query_start: pending.base,
                    query_end: pending.base + pending.count,
                    dst_offset: dst,
                });
                total_queries = dst + pending.count;
            }
        }
        if total_queries == 0 {
            return;
        }
        let staging = timestamp_staging_from(
            &self.device,
            total_queries.max(self.query_capacity),
            &mut self.query_staging,
            direct_ts,
        );
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("timestamp resolve"),
            });
        for run in &runs {
            let query_set = &batch[run.start_slice].query_set;
            let count = run.query_end - run.query_start;
            if direct_ts {
                encoder.resolve_query_set(
                    query_set,
                    run.query_start..run.query_end,
                    staging.buffer(),
                    u64::from(run.dst_offset) * 8,
                );
            } else {
                let buf = self
                    .query_buffer
                    .as_ref()
                    .expect("timing has a resolve buffer");
                encoder.resolve_query_set(query_set, run.query_start..run.query_end, buf, 0);
                encoder.copy_buffer_to_buffer(
                    buf,
                    0,
                    staging.buffer(),
                    u64::from(run.dst_offset) * 8,
                    u64::from(count) * 8,
                );
            }
        }
        let mut slices = Vec::with_capacity(batch.len());
        for (pending, dst_offset) in batch.into_iter().zip(slice_offsets) {
            if Arc::strong_count(&pending.complete) == 1 && self.ready_flags.len() < 64 {
                pending.complete.store(0, Ordering::Relaxed);
                self.ready_flags.push(pending.complete);
            }
            slices.push(PendingTimestampSlice {
                query_set: pending.query_set,
                query_base: pending.base,
                query_capacity: pending.capacity,
                frame: pending.frame,
                dst_offset,
                count: pending.count,
                meta: pending.meta,
            });
        }
        let submission = self.queue.submit([encoder.finish()]);
        let persistent = staging.is_persistent();
        let ready = self
            .ready_flags
            .pop()
            .unwrap_or_else(|| Arc::new(AtomicU8::new(0)));
        ready.store(0, Ordering::Relaxed);
        if persistent {
            let tracker = Arc::clone(&self.tracker);
            let flag = Arc::clone(&ready);
            self.queue.on_submitted_work_done(move || {
                tracker.retire();
                flag.store(1, Ordering::Release);
            });
        } else {
            track_submission(&self.queue, &self.tracker);
        }
        diag::submit(&self.device, &self.queue, "timestamp resolve");
        tracing::trace!(
            frames = slices.len(),
            total_queries,
            ?submission,
            "timestamps resolved in batch after draw completion"
        );
        self.pending_timestamps.push_back(PendingTimestamps {
            submission,
            staging,
            total_queries,
            slices,
            map_requested: persistent,
            ready,
        });
    }

    /// Reads back every pending frame's resolved timestamps whose copy
    /// has landed, oldest first — submissions complete in order, so the
    /// first unfinished one ends the drain. Never blocks.
    fn drain_timestamps(&mut self) {
        self.drain_timestamps_inner(true);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "drains pending query completion and mapped timestamp buffers in one non-blocking pass"
    )]
    fn drain_timestamps_inner(&mut self, submit_queries: bool) {
        #[cfg(target_vendor = "apple")]
        let fast_pending = self
            .metal_fast
            .as_ref()
            .is_some_and(metal_fast::MetalFastPass::has_pending);
        #[cfg(all(unix, not(target_vendor = "apple")))]
        let fast_pending = self
            .vulkan_fast
            .as_ref()
            .is_some_and(vulkan_fast::VulkanFastPass::has_pending);
        #[cfg(not(unix))]
        let fast_pending = false;
        if self.pending_queries.is_empty() && self.pending_timestamps.is_empty() && !fast_pending {
            return;
        }
        let mut polled = false;
        #[cfg(target_vendor = "apple")]
        if let Some(fast) = &mut self.metal_fast
            && fast.has_pending()
        {
            let period = f64::from(self.queue.get_timestamp_period());
            fast.drain_timings(period, &mut self.timings, &mut self.ready_flags);
            if fast.has_pending() && (submit_queries || fast.pending_len() >= 32) {
                let _ = self.device.poll(wgpu::PollType::Poll);
                diag::poll(&self.device, false);
                polled = true;
                fast.drain_timings(period, &mut self.timings, &mut self.ready_flags);
            }
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(fast) = &mut self.vulkan_fast
            && fast.has_pending()
        {
            let period = f64::from(self.queue.get_timestamp_period());
            fast.drain_timings(period, &mut self.timings, &mut self.ready_flags);
            if fast.has_pending() && (submit_queries || fast.pending_len() >= 32) {
                let _ = self.device.poll(wgpu::PollType::Poll);
                diag::poll(&self.device, false);
                polled = true;
                fast.drain_timings(period, &mut self.timings, &mut self.ready_flags);
            }
        }
        if self.pending_queries.is_empty() && self.pending_timestamps.is_empty() {
            return;
        }
        if submit_queries && !self.pending_queries.is_empty() {
            if self
                .pending_queries
                .front()
                .is_some_and(|pending| pending.complete.load(Ordering::Acquire) == 0)
            {
                // Poll dispatches completion callbacks; it never waits for GPU idle.
                let _ = self.device.poll(wgpu::PollType::Poll);
                diag::poll(&self.device, false);
                polled = true;
            }
            let mut batch = Vec::new();
            while self
                .pending_queries
                .front()
                .is_some_and(|pending| pending.complete.load(Ordering::Acquire) != 0)
            {
                batch.push(self.pending_queries.pop_front().expect("checked above"));
            }
            if !batch.is_empty() {
                self.resolve_timestamps_batch(batch);
            }
        }
        if self.pending_timestamps.is_empty() {
            return;
        }
        let period = f64::from(self.queue.get_timestamp_period());
        while let Some(pending) = self.pending_timestamps.front_mut() {
            if !pending.map_requested {
                pending.request_map();
                diag::map(
                    &self.device,
                    "timestamp staging",
                    u64::from(pending.total_queries) * 8,
                );
            }
            if pending.ready.load(Ordering::Acquire) == 0 {
                if polled {
                    break;
                }
                if self.device.poll(wgpu::PollType::Poll).is_err() {
                    break;
                }
                diag::poll(&self.device, false);
                polled = true;
            }
            match pending.ready.load(Ordering::Acquire) {
                // A failed map drops the batch's timing instead of
                // blocking every later drain.
                2 => {
                    tracing::error!(
                        frames = pending.slices.len(),
                        "the timestamp readback map failed"
                    );
                    if let Some(pending) = self.pending_timestamps.pop_front()
                        && !pending.staging.is_persistent()
                    {
                        pending.staging.buffer().unmap();
                    }
                    continue;
                }
                1 => {}
                _ => break,
            }
            let Some(pending) = self.pending_timestamps.pop_front() else {
                break;
            };
            let byte_len = usize::try_from(u64::from(pending.total_queries) * 8)
                .expect("timestamp readback size fits usize");
            let query_capacity = self.query_capacity;
            let timings = &mut self.timings;
            let mut collect_slices = |bytes: &[u8], slices: Vec<PendingTimestampSlice>| {
                let all_ticks: &[u64] = bytemuck::cast_slice(bytes);
                let mut recycled = Vec::with_capacity(slices.len());
                for slice in slices {
                    let start = slice.dst_offset as usize;
                    let end = start + slice.count as usize;
                    let ticks = &all_ticks[start..end];
                    tracing::trace!(frame = slice.frame.get(), period, ?ticks, "timestamp ticks");
                    #[expect(clippy::cast_precision_loss)]
                    let delta = |from: usize, to: usize| {
                        ticks
                            .get(to)
                            .zip(ticks.get(from))
                            .filter(|(end, start)| end > start)
                            .map(|(end, start)| period * (end - start) as f64 * 1e-9)
                    };
                    let timing = FrameTiming {
                        frame: slice.frame,
                        // The frame's GPU time runs from the first pass's
                        // start to the last pass's end.
                        gpu_seconds: delta(0, slice.count as usize - 1),
                        passes: slice
                            .meta
                            .into_iter()
                            .enumerate()
                            .map(|(i, meta)| PassTiming {
                                name: meta.name.into_owned(),
                                width: meta.width,
                                height: meta.height,
                                format: meta.format,
                                gpu_seconds: delta(2 * i, 2 * i + 1),
                            })
                            .collect(),
                    };
                    tracing::debug!(
                        frame = timing.frame.get(),
                        passes = timing.passes.len(),
                        gpu_ms = timing.gpu_seconds.map(|s| s * 1e3),
                        "frame timed"
                    );
                    timings.push(timing);
                    if slice.query_capacity >= query_capacity {
                        recycled.push((slice.query_set, slice.query_base, slice.query_capacity));
                    }
                }
                recycled
            };
            let slices_out = if let Some(bytes) = pending.staging.as_slice(byte_len) {
                collect_slices(bytes, pending.slices)
            } else {
                let mapped_guard = pending
                    .staging
                    .buffer()
                    .slice(..u64::from(pending.total_queries) * 8)
                    .get_mapped_range()
                    .expect("buffer range is mapped and not overlapping");
                collect_slices(&mapped_guard, pending.slices)
            };
            self.query_pool.extend(slices_out);
            if !pending.staging.is_persistent() {
                pending.staging.buffer().unmap();
            }
            if pending.staging.size() >= u64::from(self.query_capacity) * 8
                && self.query_staging.len() < 2
            {
                self.query_staging.push(pending.staging);
            }
            if Arc::strong_count(&pending.ready) == 1 && self.ready_flags.len() < 64 {
                pending.ready.store(0, Ordering::Relaxed);
                self.ready_flags.push(pending.ready);
            }
        }
    }

    /// Acquires a frame's queries and grows the resolve buffer if needed.
    /// All surfaces are lowered before encoding, so replacing an undersized
    /// active set here cannot discard samples already written this frame.
    fn ensure_query_capacity(&mut self, queries: u32) {
        if queries <= self.query_capacity && self.query_set.is_some() {
            return;
        }
        let capacity = queries.next_power_of_two().max(2).max(self.query_capacity);
        if let Some(index) = self
            .query_pool
            .iter()
            .position(|(_, _, size)| *size == capacity)
        {
            let (set, base, _) = self.query_pool.swap_remove(index);
            self.query_set = Some(set);
            self.query_base = base;
        } else {
            let slots = (wgpu::QUERY_SET_MAX_QUERIES / capacity).clamp(1, TIMESTAMP_FRAMES_PER_SET);
            let set = self.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: capacity * slots,
            });
            diag::create(&self.device, "frame timestamps", 0);
            self.query_pool
                .extend((1..slots).map(|slot| (set.clone(), slot * capacity, capacity)));
            self.query_set = Some(set);
            self.query_base = 0;
            tracing::debug!(capacity, slots, "timestamp query ranges allocated");
        }
        if capacity > self.query_capacity {
            if !self
                .device
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
            {
                let old = self.query_buffer.as_ref().map_or(0, wgpu::Buffer::size);
                self.query_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("timestamp resolve"),
                    size: u64::from(capacity) * 8,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }));
                diag::grow(
                    &self.device,
                    "timestamp resolve",
                    diag::Class::Query,
                    old,
                    u64::from(capacity) * 8,
                    0,
                    true,
                );
            }
            self.query_capacity = capacity;
            self.query_pool.retain(|(_, _, size)| *size >= capacity);
        }
    }
}

/// A registered image's texture of `size`, holding `data`'s texels in
/// their storage format.
///
/// The texture's allocation and the texel upload each run under an
/// out-of-memory error scope, so an allocation the device cannot back is
/// this call's error rather than an uncaptured device error — a panic in
/// wgpu's handler on native targets, a console message the browser
/// reports to no one. The scope resolves asynchronously: native targets
/// block on it, and the browser awaits it on its event loop. A failed
/// allocation is returned before anything uses its handle.
///
/// # Errors
/// [`ResourceError::Image`] when the device cannot back the texture or
/// its upload.
#[cfg_attr(
    target_arch = "wasm32",
    allow(
        clippy::future_not_send,
        reason = "the browser engine runs this future on the page's event loop; whether wgpu's handles are Send on wasm32 depends on the backends the build enables"
    )
)]
async fn upload_image(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    (width, height): (u32, u32),
    data: &image_storage::Upload<'_>,
) -> Result<GpuImage, ResourceError> {
    let (bw, bh) = data.format.block_dimensions();
    let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let (texture, view) = create_target(
        device,
        "image",
        (width.div_ceil(bw) * bw, height.div_ceil(bh) * bh),
        image_usage(device, data.format, (width, height)),
        data.format,
    );
    if let Some(error) = scope.pop().await {
        return Err(ResourceError::Image(format!(
            "{width}x{height} texture allocation failed: {error}"
        )));
    }
    diag::create(device, "image", image_storage::bytes(&texture));
    write_image(device, queue, &texture, (width, height), data).await?;
    Ok(GpuImage {
        revision: 0,
        texture,
        view,
        width,
        height,
        sampling_flags: data.flags,
    })
}

/// Writes `data`'s texels over the whole of an image texture of `size`
/// in `data`'s storage format.
///
/// The upload runs under an out-of-memory error scope, as in
/// [`upload_image`].
///
/// # Errors
/// [`ResourceError::Image`] when the device cannot back the upload's
/// staging memory; the texture keeps its previous texels.
#[cfg_attr(
    target_arch = "wasm32",
    allow(
        clippy::future_not_send,
        reason = "the browser engine runs this future on the page's event loop; whether wgpu's handles are Send on wasm32 depends on the backends the build enables"
    )
)]
async fn write_image(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    (width, height): (u32, u32),
    data: &image_storage::Upload<'_>,
) -> Result<(), ResourceError> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    write_texels(
        device,
        queue,
        "image",
        texture,
        data.format,
        (width, height),
        &data.bytes,
    );
    scope.pop().await.map_or(Ok(()), |error| {
        Err(ResourceError::Image(format!(
            "{width}x{height} upload failed: {error}"
        )))
    })
}

/// [`write_image`]'s unscoped copy: the texture's whole `bytes`, an
/// image of `size` in the storage `format`, in the block-row bands
/// [`upload_bands`] decides, so no `write_texture` exceeds the device's
/// `max_buffer_size`. A browser stages a `writeTexture` through one
/// internal buffer of the upload's size and rejects it above that
/// limit, silently dropping the image (#2793); a texture under the
/// limit uploads in the single band it is one of.
fn write_texels(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &'static str,
    texture: &wgpu::Texture,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
    bytes: &[u8],
) {
    let (bw, bh) = format.block_dimensions();
    let row = block_row_bytes(format, width);
    let pitch = u32::try_from(row).expect("a texture row's bytes fit u32");
    let block_rows = height.div_ceil(bh);
    for (first, rows) in upload_bands(row, block_rows, device.limits().max_buffer_size) {
        let offset = usize::try_from(u64::from(first) * row).expect("band offset fits usize");
        let len = usize::try_from(u64::from(rows) * row).expect("band bytes fit usize");
        let y = first * bh;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &bytes[offset..offset + len],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: Some(rows),
            },
            // A block format's texture is allocated in whole blocks, so
            // the band covers its blocks' full extent.
            wgpu::Extent3d {
                width: width.div_ceil(bw) * bw,
                height: rows * bh,
                depth_or_array_layers: 1,
            },
        );
        diag::upload(
            device,
            label,
            len as u64,
            Some((0, y, width, (rows * bh).min(height - y))),
        );
    }
}

/// The bytes of one row of `format`'s blocks across `width` texels.
fn block_row_bytes(format: wgpu::TextureFormat, width: u32) -> u64 {
    let (bw, _) = format.block_dimensions();
    u64::from(width.div_ceil(bw))
        * u64::from(
            format
                .block_copy_size(None)
                .expect("an image format is a colour format"),
        )
}

/// The usage of an image texture of `size` in `format` that
/// [`write_texels`] fills.
///
/// A texture that uploads in more than one band receives partial writes,
/// and an implementation zero-initializes a texture before its first
/// partial write. Without `RENDER_ATTACHMENT` the browser's
/// implementation clears it through one staging buffer the size of the
/// whole texture, which exceeds `max_buffer_size` exactly when banding is
/// needed and fails every later write on the device (#2793); with it, the
/// clear is a render pass.
///
/// # Panics
/// When a block-compressed image needs more than one band: such a format
/// cannot be a render attachment, so the browser could not clear it. It
/// stores one byte a texel, so one band holds any image whose texel count
/// fits `max_buffer_size` — every 16384 × 16384 image at WebGPU's default
/// 256 MiB.
fn image_usage(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
) -> wgpu::TextureUsages {
    let usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
    let bands = upload_bands(
        block_row_bytes(format, width),
        height.div_ceil(format.block_dimensions().1),
        device.limits().max_buffer_size,
    );
    if bands.count() > 1 {
        assert!(
            !format.is_compressed(),
            "a {width}x{height} {format:?} image needs a banded upload, which a \
             block-compressed texture cannot be cleared for"
        );
        usage | wgpu::TextureUsages::RENDER_ATTACHMENT
    } else {
        usage
    }
}

/// The `(first_row, rows)` bands an upload of `rows` rows of `row` bytes
/// each splits into so that every band stays within `limit` staging
/// bytes: each band is the largest whole number of rows that fits, and
/// the last takes what remains. A row is a row of blocks for a
/// block-compressed format.
///
/// # Panics
/// When a single row exceeds `limit` — unreachable for an image
/// [`cherenkov::ImageLimits`] admits, whose widest row is its largest
/// dimension in eight-byte texels (128 KiB at 16384), far under the
/// smallest `max_buffer_size` a WebGPU device reports.
fn upload_bands(row: u64, rows: u32, limit: u64) -> impl Iterator<Item = (u32, u32)> {
    assert!(
        0 < row && row <= limit,
        "a {row}-byte row exceeds the {limit}-byte staging limit"
    );
    let band = u32::try_from(limit / row).unwrap_or(u32::MAX);
    (0..rows.div_ceil(band)).map(move |i| {
        let first = i * band;
        (first, band.min(rows - first))
    })
}

fn create_gpu_image(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &'static str,
    (width, height): (u32, u32),
    data: &image_storage::Upload<'_>,
) -> GpuImage {
    let (texture, view) = create_target(
        device,
        label,
        (width, height),
        image_usage(device, data.format, (width, height)),
        data.format,
    );
    write_texels(
        device,
        queue,
        label,
        &texture,
        data.format,
        (width, height),
        &data.bytes,
    );
    GpuImage {
        revision: 0,
        sampling_flags: data.flags,
        texture,
        view,
        width,
        height,
    }
}

/// A browser completion with the same configured timeout as native waits.
#[cfg(target_arch = "wasm32")]
#[expect(
    clippy::future_not_send,
    reason = "the browser engine is single-threaded and its futures run on the page's event loop"
)]
async fn browser_wait<T>(
    rx: futures_channel::oneshot::Receiver<T>,
    timeout: std::time::Duration,
    what: &'static str,
) -> Result<T, RenderError> {
    use futures_util::future::{Either, select};
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    match select(
        Box::pin(rx),
        Box::pin(gloo_timers::future::TimeoutFuture::new(millis)),
    )
    .await
    {
        Either::Left((Ok(value), _)) => Ok(value),
        Either::Left((Err(_), _)) => Err(RenderError::DeviceLost),
        Either::Right(_) => Err(RenderError::Timeout { what, timeout }),
    }
}

/// wasm: collects every `(format_slot, phase, gpu)` coverage pipeline cell
/// that `encode_surface` may bind for `pass`.
///
/// Simple coverage (`gpu = false`) cannot skip `WORKING_FORMAT` or
/// `scratch_format`: wasm init only prepares `Opaque` and `Partial` on
/// `WORKING_FORMAT` (leaving `PartialAnalytic` and `PartialShadow` as `None`)
/// and prepares no coverage slots for a distinct `scratch_format`.
#[cfg(any(target_arch = "wasm32", test))]
fn collect_lazy_coverage(
    pass: &lower::Pass,
    format: wgpu::TextureFormat,
    coverage: &mut FxHashSet<(usize, CoveragePhase, bool)>,
) {
    if !coverage_order(pass) {
        return;
    }
    let format_i = format_slot(format);
    let simple_partial = if pass.has_analytic_path {
        CoveragePhase::PartialAnalytic
    } else {
        CoveragePhase::Partial
    };
    let initial_partial = pass.hoisted_waves.first().map_or_else(
        || {
            if pass
                .ranges
                .first()
                .is_some_and(|r| r.gpu.is_none() && r.variant == ShaderVariant::Shadow)
            {
                CoveragePhase::PartialShadow
            } else {
                simple_partial
            }
        },
        |first_wave| {
            if first_wave.shadow_count > 0 {
                CoveragePhase::PartialShadow
            } else {
                simple_partial
            }
        },
    );
    coverage.insert((format_i, CoveragePhase::Opaque, false));
    coverage.insert((format_i, initial_partial, false));
    for wave in &pass.hoisted_waves {
        if wave.shadow_count > 0 {
            coverage.insert((format_i, CoveragePhase::PartialShadow, false));
        }
        if wave.simple_count > 0 {
            coverage.insert((format_i, simple_partial, false));
        }
    }
    for range in &pass.ranges {
        if range.gpu.is_some() {
            coverage.insert((format_i, CoveragePhase::Opaque, true));
            coverage.insert((format_i, CoveragePhase::Partial, true));
        } else if range.variant == ShaderVariant::Shadow {
            coverage.insert((format_i, CoveragePhase::PartialShadow, false));
        } else {
            coverage.insert((format_i, simple_partial, false));
        }
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn coverage_slot_needs_prepare<T>(
    slots: &[[Option<T>; 4]; 2],
    phase: CoveragePhase,
    gpu: bool,
) -> bool {
    slots[usize::from(gpu)][phase as usize].is_none()
}

#[cfg(target_arch = "wasm32")]
impl GpuCore {
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_filters(
        &self,
        filters: &mut filter::Registry,
        filter_pipelines: &std::rc::Rc<filtrate::PipelineCache>,
        surface: SurfaceId,
    ) -> Result<(), RenderError> {
        let surface = &self.surfaces[&surface];
        let uses: Vec<_> = surface
            .frame
            .filters
            .iter()
            .map(|(pass, id)| {
                let format = match surface.frame.passes[*pass].target {
                    Target::Scratch(_) => surface.scratch[&surface
                        .composition
                        .scratch_slot(*pass, surface.frame.passes[*pass].target)]
                        .texture
                        .format(),
                    Target::Backdrop { group, region } => surface.backdrop_groups[&group].captures
                        [region as usize]
                        .target
                        .texture
                        .format(),
                    Target::Part(_) | Target::Plane(_) => surface.format,
                    Target::Projected(key) => {
                        projective_entry(&surface.projective, key).texture.format()
                    }
                };
                (*id, format)
            })
            .collect();
        for (id, format) in uses {
            filters
                .prepare(
                    id,
                    &filtrate::EffectContext {
                        device: &self.device,
                        queue: &self.queue,
                        input_format: format,
                        output_format: format,
                        pipelines: filter_pipelines,
                    },
                )
                .await?;
        }
        Ok(())
    }

    /// wasm: the lazily built pipelines a frame's lowered passes need —
    /// core `(variant, format, replace)` cells for `ShaderVariant::Union`
    /// and `ShaderVariant::Image` ranges,
    /// and every backdrop effect slot they draw that registration did not
    /// build (a union-shaped or replace pipeline) — prepared ahead of
    /// encode, which cannot await pipeline creation. The union engine
    /// module materializes here too, on the first frame that actually
    /// draws a union or outer-band member.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_pipelines(&mut self, surface: SurfaceId) -> Result<(), RenderError> {
        let surface = &self.surfaces[&surface];
        // (variant index, format slot, replace) demand-built core cells
        // and (shader id, union, replace, format slot) effect slots the
        // frame draws.
        let mut core = FxHashSet::default();
        let mut effects = FxHashSet::default();
        let mut content_effects = FxHashSet::default();
        // `(format slot, phase, gpu)` coverage pipeline cells a coverage pass
        // draws with; `prepare_lazy_coverage` skips cells already built at init.
        let mut coverage = FxHashSet::default();
        let mut analytic = FxHashSet::default();
        for (index, pass) in surface.frame.passes.iter().enumerate() {
            let format = match pass.target {
                Target::Scratch(_) => {
                    if surface.composition.materialization(index).is_none() {
                        continue;
                    }
                    surface.scratch[&surface.composition.scratch_slot(index, pass.target)]
                        .texture
                        .format()
                }
                Target::Backdrop { group, region } => surface.backdrop_groups[&group].captures
                    [region as usize]
                    .target
                    .texture
                    .format(),
                Target::Part(_) | Target::Plane(_) => surface.format,
                Target::Projected(key) => {
                    projective_entry(&surface.projective, key).texture.format()
                }
            };
            let format_i = format_slot(format);
            // Init builds every eager core cell of the working and scratch
            // formats; a surface's own format has none of them.
            let eager = format == WORKING_FORMAT || format == self.scratch_format;
            if coverage_order(pass) {
                collect_lazy_coverage(pass, format, &mut coverage);
            } else if painter_analytic(pass) {
                let rect_only = (pass.vertex_flags & lower::PASS_GENERAL_SHAPE) == 0;
                for range in &pass.ranges {
                    analytic.insert((format_i, range.variant == ShaderVariant::Shadow, rect_only));
                }
            } else if (pass.vertex_flags & lower::PASS_GENERAL_SHAPE) == 0 {
                analytic.insert((format_i, false, true));
            }
            for range in &pass.ranges {
                let union = range.variant == ShaderVariant::Union;
                let module = variant_index(range.module());
                if let PipelineKind::Effect { id, replace } = range.pipeline {
                    effects.insert((id, union, replace, format_i));
                } else if let PipelineKind::ContentEffect { id, replace } = range.pipeline {
                    content_effects.insert((id, replace, format_i));
                } else if !EAGER_CORE_VARIANTS.contains(&module)
                    || (!eager
                        && !matches!(range.pipeline, PipelineKind::Projective { .. })
                        && !matches!(range.image, Some(lower::ImageSource::Content(_))))
                {
                    core.insert((module, format_i, range.pipeline == PipelineKind::Replace));
                }
            }
        }
        for (variant, format_i, replace) in core {
            self.prepare_lazy_core(variant, format_i, replace).await?;
        }
        for (format_i, phase, gpu) in coverage {
            self.prepare_lazy_coverage(format_i, phase, gpu).await?;
        }
        for (format_i, has_shadow, rect_only) in analytic {
            self.prepare_lazy_painter_analytic(format_i, has_shadow, rect_only)
                .await?;
        }
        for (id, union, replace, format_i) in effects {
            self.prepare_lazy_effect(id, union, replace, format_i)
                .await?;
        }
        for (id, replace, format_i) in content_effects {
            self.prepare_lazy_content_effect(id, replace, format_i)
                .await?;
        }
        Ok(())
    }

    /// wasm: builds one demand-built backdrop-effect pipeline slot if missing.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_effect(
        &mut self,
        id: u64,
        union: bool,
        replace: bool,
        format_i: usize,
    ) -> Result<(), RenderError> {
        let Some(entry) = self.backdrop_shaders.get_mut(&id) else {
            return Ok(());
        };
        let replace_i = usize::from(replace);
        let missing = if union {
            entry.union[replace_i][format_i].is_none()
        } else {
            entry.plain[replace_i][format_i].is_none()
        };
        if !missing {
            return Ok(());
        }
        let module = if union {
            &*entry.union_module.get_or_insert_with(|| {
                self.device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("backdrop effect (union)"),
                        source: wgpu::ShaderSource::Wgsl((&*entry.union_source).into()),
                    })
            })
        } else {
            &entry.plain_module
        };
        let built = create_pipeline(
            &self.device,
            &self.config,
            &self.pipeline_layout,
            self.pipeline_cache.handle.as_ref(),
            &shaders::wgsl_painter_program(module),
            RENDER_FORMATS[format_i],
            CoveragePass::Painter(replace),
        )
        .await
        .map_err(|e| RenderError::Render(e.to_string()))?;
        let cells = if union {
            &mut entry.union
        } else {
            &mut entry.plain
        };
        cells[replace_i][format_i] = Some(built);
        Ok(())
    }

    /// wasm: builds one demand-built content-effect pipeline slot if missing.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_content_effect(
        &mut self,
        id: u64,
        replace: bool,
        format_i: usize,
    ) -> Result<(), RenderError> {
        let Some(entry) = self.content_shaders.get_mut(&id) else {
            return Ok(());
        };
        let replace_i = usize::from(replace);
        if entry.pipelines[replace_i][format_i].is_some() {
            return Ok(());
        }
        let built = create_pipeline(
            &self.device,
            &self.config,
            &self.pipeline_layout,
            self.pipeline_cache.handle.as_ref(),
            &shaders::wgsl_painter_program(&entry.module),
            RENDER_FORMATS[format_i],
            CoveragePass::Painter(replace),
        )
        .await
        .map_err(|e| RenderError::Render(e.to_string()))?;
        entry.pipelines[replace_i][format_i] = Some(built);
        Ok(())
    }

    /// wasm: the demand-built core cell `(variant, format slot, replace)`
    /// not built at initialization, with its engine module.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_core(
        &mut self,
        variant: usize,
        format_i: usize,
        replace: bool,
    ) -> Result<(), RenderError> {
        let cell = &mut self.pipelines[format_i][usize::from(replace)][variant];
        if cell.is_some() {
            return Ok(());
        }
        let module = self
            .lazy_modules
            .entry((variant, format_i))
            .or_insert_with(|| {
                self.shader_delivery.engine_programs(
                    &self.device,
                    variant,
                    RENDER_FORMATS[format_i],
                )
            });
        let mode = CoveragePass::Painter(replace);
        *cell = Some(
            create_pipeline(
                &self.device,
                &self.config,
                &self.pipeline_layout,
                self.pipeline_cache.handle.as_ref(),
                &module[mode.program()],
                RENDER_FORMATS[format_i],
                mode,
            )
            .await
            .map_err(|e| RenderError::Render(e.to_string()))?,
        );
        Ok(())
    }

    /// wasm: builds one coverage phase pipeline if `init` did not already prepare it.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_coverage(
        &mut self,
        format_i: usize,
        phase: CoveragePhase,
        gpu: bool,
    ) -> Result<(), RenderError> {
        if !coverage_slot_needs_prepare(&self.coverage_pipelines[format_i], phase, gpu) {
            return Ok(());
        }
        let phase_variant = if gpu {
            variant_index(ShaderVariant::Cell)
        } else if matches!(phase, CoveragePhase::PartialShadow) {
            variant_index(ShaderVariant::Shadow)
        } else {
            variant_index(ShaderVariant::Simple)
        };
        let module = self
            .lazy_modules
            .entry((phase_variant, format_i))
            .or_insert_with(|| {
                self.shader_delivery.engine_programs(
                    &self.device,
                    phase_variant,
                    RENDER_FORMATS[format_i],
                )
            });
        let mode = CoveragePass::Coverage(phase);
        self.coverage_pipelines[format_i][usize::from(gpu)][phase as usize] = Some(
            create_pipeline(
                &self.device,
                &self.config,
                &self.pipeline_layout,
                self.pipeline_cache.handle.as_ref(),
                &module[mode.program()],
                RENDER_FORMATS[format_i],
                mode,
            )
            .await
            .map_err(|e| RenderError::Render(e.to_string()))?,
        );
        Ok(())
    }

    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn prepare_lazy_painter_analytic(
        &mut self,
        format_i: usize,
        has_shadow: bool,
        rect_only: bool,
    ) -> Result<(), RenderError> {
        let slot = painter_analytic_slot(has_shadow, rect_only);
        let cell = &mut self.painter_analytic_pipelines[format_i][slot];
        if cell.is_none() {
            let variant = if has_shadow {
                variant_index(ShaderVariant::Shadow)
            } else {
                variant_index(ShaderVariant::Simple)
            };
            let module = self
                .lazy_modules
                .entry((variant, format_i))
                .or_insert_with(|| {
                    self.shader_delivery.engine_programs(
                        &self.device,
                        variant,
                        RENDER_FORMATS[format_i],
                    )
                });
            let mode = if !has_shadow && rect_only {
                CoveragePass::PainterAnalyticRect
            } else {
                CoveragePass::PainterAnalytic
            };
            *cell = Some(
                create_pipeline(
                    &self.device,
                    &self.config,
                    &self.pipeline_layout,
                    self.pipeline_cache.handle.as_ref(),
                    &module[mode.program()],
                    RENDER_FORMATS[format_i],
                    mode,
                )
                .await
                .map_err(|e| RenderError::Render(e.to_string()))?,
            );
        }
        if !has_shadow && rect_only && self.painter_rect_pipelines[format_i].is_none() {
            let variant = variant_index(ShaderVariant::Simple);
            let module = self
                .lazy_modules
                .entry((variant, format_i))
                .or_insert_with(|| {
                    self.shader_delivery.engine_programs(
                        &self.device,
                        variant,
                        RENDER_FORMATS[format_i],
                    )
                });
            let mode = CoveragePass::PainterRect;
            self.painter_rect_pipelines[format_i] = Some(
                create_pipeline(
                    &self.device,
                    &self.config,
                    &self.pipeline_layout,
                    self.pipeline_cache.handle.as_ref(),
                    &module[mode.program()],
                    RENDER_FORMATS[format_i],
                    mode,
                )
                .await
                .map_err(|e| RenderError::Render(e.to_string()))?,
            );
        }
        Ok(())
    }
}

/// Engine teardown: surface drops retire the last frame leases into the
/// device release queue, and a release only becomes safe to destroy once
/// the release submission completes — `release.destroy` runs on the
/// submission's completion callback, so shutdown submits the pending
/// releases and joins the queue once. A CPU wait at teardown is a host
/// join, not a producer fence wait; the no-CPU-wait contract covers
/// steady-state submissions only. Without this the imported images,
/// memories and semaphores — and the driver-held fds behind them — outlive
/// the engine until device destroy (#166 fd accounting).
/// Waits for a submission's completion — a deadline on GPU progress,
/// not on the wait itself. Each `wait_timeout` window that elapses is
/// judged against [`SubmissionTracker`]: any submission retiring inside
/// the window proves a slow adapter is still draining, so the wait
/// warns and opens another window; a whole window with zero retirements
/// is a wedged queue and fails as [`RenderError::Timeout`]. Device loss
/// still surfaces immediately as [`RenderError::DeviceLost`].
///
/// A timed-out wait abandons a submission that may never retire, and
/// wgpu destroys a queue only after its work completes: dropping the
/// queue's last handle waits for idle without a bound. The caller
/// therefore leaks one handle on a timeout, which keeps the queue
/// alive until the process exits, so no later drop of the engine or
/// of a host's [`SharedDevice`](crate::interop::SharedDevice) clones
/// can wait on the abandoned submission (water-rs/waterui#3157).
#[cfg(not(target_arch = "wasm32"))]
fn wait_submission(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tracker: &SubmissionTracker,
    wait_timeout: Duration,
    submission: &wgpu::SubmissionIndex,
    what: &'static str,
) -> Result<(), RenderError> {
    wait_with_progress(
        what,
        wait_timeout,
        submission,
        || {
            let status = device.poll(wgpu::PollType::Wait {
                submission_index: Some(submission.clone()),
                timeout: Some(wait_timeout),
            });
            diag::poll(device, status.is_ok());
            status
        },
        || tracker.retired(),
    )
    .inspect_err(|error| {
        if matches!(error, RenderError::Timeout { .. }) {
            std::mem::forget(queue.clone());
        }
    })
}

#[cfg(all(unix, not(target_vendor = "apple")))]
impl GpuCore {
    fn flush_native_releases(&mut self) -> Option<wgpu::SubmissionIndex> {
        let native = self.native.as_mut()?;
        let mut releases = external::vulkan::drain_releases(native);
        if releases.is_empty() {
            return None;
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("external frame release"),
            });
        // SAFETY: `encoder` is a live Vulkan encoder; its `cb` is
        // recording while the release barriers are encoded.
        unsafe {
            encoder.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                let hal = hal.expect("vulkan encoder");
                let cb = hal.raw_handle();
                for release in &releases {
                    release.encode_barrier(&native.shared, cb);
                }
            });
        }
        let submission = {
            let _submit = self.submit_lock.lock().expect("submit guard");
            // SAFETY: `self.queue` is the engine's own queue; Vulkan is
            // asserted by `expect`.
            let hal_queue =
                unsafe { self.queue.as_hal::<wgpu::hal::vulkan::Api>() }.expect("vulkan queue");
            for release in &releases {
                for (semaphore, value) in release.signals() {
                    hal_queue.add_signal_semaphore(semaphore, value);
                }
            }
            self.queue.submit([encoder.finish()])
        };
        track_submission(&self.queue, &self.tracker);
        let shared = native.shared.clone();
        for release in &mut releases {
            // Same ordering as the frame submit path: export while the
            // release signal is still pending, before destruction.
            release.export_fence(&shared);
            if let Some(flag) = &release.submitted_flag {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
            if let Some(state) = &release.state {
                *state.lock().expect("generation state") =
                    external::vulkan::State::ReleaseSubmitted;
            }
        }
        // Deferred destroys run before `release.destroy` on the same
        // completion: work-done callbacks fire in registration order, and
        // an evicted set's `free_descriptor_sets` needs its pool alive —
        // the pool dies in `release.destroy` below, not before.
        let destroys = external::vulkan::drain_destroys(native);
        if !destroys.is_empty() {
            let device = native.shared.vk.device.clone();
            self.queue.on_submitted_work_done(move || {
                for item in destroys {
                    // SAFETY: `item` was queued for deferred destroy and
                    // runs once every referencing submission completed —
                    // the contract the queue callback fires under.
                    unsafe { item.destroy(&device) };
                }
            });
        }
        self.queue.on_submitted_work_done(move || {
            for release in releases {
                release.destroy(&shared);
            }
        });
        submission
    }
}

/// Drop `GpuCore`: surfaces drop before fields so pending external-frame
/// leases flush and join once while the native context and queue still live.
/// In windowed hosts `Engine::Drop` moves `GpuCore` onto `blocking::unblock`,
/// so this queue wait never runs on the UI/main thread (#3753).
#[cfg(all(unix, not(target_vendor = "apple")))]
impl Drop for GpuCore {
    fn drop(&mut self) {
        // Surfaces drop before fields: retire their frame leases while the
        // native context and queue still live.
        self.surfaces.clear();
        if self.native.is_some()
            && let Some(submission) = self.flush_native_releases()
        {
            // Completion callbacks run under the poll; a timeout leaves
            // the releases queued — the device drop reclaims the objects.
            drop(wait_submission(
                &self.device,
                &self.queue,
                &self.tracker,
                self.wait_timeout,
                &submission,
                "external frame teardown",
            ));
        }
    }
}

fn notify_texture(
    sender: Option<&std::sync::mpsc::Sender<wgpu::Texture>>,
    texture: &wgpu::Texture,
) {
    if let Some(sender) = sender {
        let _ = sender.send(texture.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives the window decision with scripted poll outcomes and a
    /// scripted retirement frontier — no device needed.
    fn drive(
        polls: impl IntoIterator<Item = Result<wgpu::PollStatus, wgpu::PollError>>,
        retired: impl IntoIterator<Item = u64>,
    ) -> Result<(), RenderError> {
        let mut polls = polls.into_iter();
        let mut retired = retired.into_iter();
        wait_with_progress::<u64>(
            "test wait",
            Duration::from_secs(30),
            &0,
            move || polls.next().expect("scripted poll"),
            move || retired.next().expect("scripted frontier"),
        )
    }

    /// A registered backdrop effect validates through the same path as a
    /// material registration: the composed module calls `quantizeToF16`,
    /// which needs the engine's capability floor at runtime as in `build.rs`.
    #[test]
    fn backdrop_effect_registration_validates() {
        let source = cherenkov::BackdropShaderSource::wgsl(
            "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
                return backdrop_sample(px.p);
            }",
        );
        GpuRenderer::validate_backdrop_shader(&source)
            .expect("a minimal backdrop effect passes runtime validation");
    }

    #[test]
    fn wait_returns_when_the_submission_completes() {
        let outcome = drive([Ok(wgpu::PollStatus::WaitSucceeded)], [0]);
        assert!(outcome.is_ok());
    }

    #[test]
    fn progress_inside_a_window_keeps_the_wait_open() {
        // Two elapsed windows while the frontier still advances — a slow
        // but draining queue — then completion: the wait succeeds.
        let outcome = drive(
            [
                Err(wgpu::PollError::Timeout),
                Err(wgpu::PollError::Timeout),
                Ok(wgpu::PollStatus::WaitSucceeded),
            ],
            [0, 1, 2],
        );
        assert!(outcome.is_ok());
    }

    #[test]
    fn a_window_with_no_progress_times_out() {
        // The frontier never moves across the first elapsed window: the
        // queue is wedged and the wait fails instead of opening another.
        let outcome = drive(
            [
                Err(wgpu::PollError::Timeout),
                Ok(wgpu::PollStatus::WaitSucceeded),
            ],
            [0, 0],
        );
        assert!(matches!(
            outcome,
            Err(RenderError::Timeout {
                what: "test wait",
                ..
            })
        ));
    }

    #[test]
    fn poll_errors_other_than_timeout_still_fail_fast() {
        let outcome = drive([Err(wgpu::PollError::WrongSubmissionIndex(9, 3))], [0]);
        assert!(matches!(outcome, Err(RenderError::DeviceLost)));
    }

    /// A commit's emptied `CellWrites` shell keeps its list capacities
    /// for reuse; `trim` replaces the container so a pressured engine
    /// retains none of them (#2711).
    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn trim_releases_the_reused_commit_lists() {
        let mut renderer = match init(GpuConfig::default()) {
            Ok((core, _)) => GpuRenderer::adopt(core),
            Err(EngineError::Backend(_)) => return,
            Err(e) => panic!("engine init failed: {e}"),
        };
        renderer.commit_writes.push_arena(vec![0xAB; 64]);
        assert!(renderer.commit_writes.heap_bytes() > 0);
        renderer.trim(Pressure::Moderate);
        assert_eq!(
            renderer.commit_writes.heap_bytes(),
            0,
            "a trimmed engine retains no commit_writes capacity"
        );
    }

    /// The browser stages a `writeTexture` through one buffer of the
    /// upload's size, so [`upload_bands`] keeps every band within the
    /// staging limit (#2793).
    #[test]
    fn upload_bands_stay_within_the_staging_limit() {
        let mib = 1024 * 1024;
        let limit = 256 * mib;
        // An image under the limit is one band.
        assert_eq!(
            upload_bands(4096 * 8, 4096, limit).collect::<Vec<_>>(),
            [(0, 4096)]
        );
        // The issue's case: 8192×8192 f16 texels (512 MiB) at a 256 MiB
        // limit is two bands of 4096 rows.
        assert_eq!(
            upload_bands(8192 * 8, 8192, limit).collect::<Vec<_>>(),
            [(0, 4096), (4096, 4096)]
        );
        // An odd height leaves a short last band.
        assert_eq!(
            upload_bands(8192 * 8, 4097, limit).collect::<Vec<_>>(),
            [(0, 4096), (4096, 1)]
        );
        // Bands cover every row exactly once.
        let mut covered = 0;
        for (first_row, rows) in upload_bands(4096 * 8, 20011, mib) {
            assert_eq!(first_row, covered);
            covered += rows;
        }
        assert_eq!(covered, 20011);
    }

    #[test]
    fn part_painted_tracks_only_painted_band_regions() {
        let mut frame = lower::Frame::default();
        let mut inst_top = instance::Instance::new(instance::KIND_FILL);
        inst_top.affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        inst_top.bounds = [10.0, 5.0, 30.0, 15.0];
        let mut inst_bottom = instance::Instance::new(instance::KIND_FILL);
        inst_bottom.affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        inst_bottom.bounds = [60.0, 200.0, 100.0, 212.0];
        frame.instances.push(inst_top);
        frame.instances.push(inst_bottom);
        // Pass targeting Part(0) is the base surface and must not populate bands.
        frame.passes.push(lower::Pass {
            color_range: present::ColorRange::Standard,
            target: lower::Target::Part(0),
            clear: Some([1.0, 1.0, 1.0, 1.0]),
            ranges: Vec::new(),
            space: cherenkov::BlendSpace::Linear,
            region: [0, 0, 300, 400],
            backdrop_copy: None,
            capture: None,
            tier_ranges: [0..0, 0..0],
            has_opaque_interior: false,
            has_analytic_path: false,
            vertex_flags: 0,
            hoisted_waves: Vec::new(),
        });
        // Part(1) clears to transparent black ([0.0; 4]) and paints nothing:
        // painted region stays empty.
        frame.passes.push(lower::Pass {
            color_range: present::ColorRange::Standard,
            target: lower::Target::Part(1),
            clear: Some([0.0; 4]),
            ranges: Vec::new(),
            space: cherenkov::BlendSpace::Linear,
            region: [0, 0, 300, 400],
            backdrop_copy: None,
            capture: None,
            tier_ranges: [0..0, 0..0],
            has_opaque_interior: false,
            has_analytic_path: false,
            vertex_flags: 0,
            hoisted_waves: Vec::new(),
        });
        // Part(2) clears to transparent black and draws two disjoint items.
        frame.passes.push(lower::Pass {
            color_range: present::ColorRange::Standard,
            target: lower::Target::Part(2),
            clear: Some([0.0; 4]),
            ranges: vec![lower::DrawRange {
                instances: 0..2,
                source: None,
                image: None,
                mask: None,
                pipeline: lower::PipelineKind::SrcOver,
                variant: lower::ShaderVariant::Simple,
                gpu: None,
            }],
            space: cherenkov::BlendSpace::Linear,
            region: [0, 0, 300, 400],
            backdrop_copy: None,
            capture: None,
            tier_ranges: [0..0, 0..0],
            has_opaque_interior: false,
            has_analytic_path: false,
            vertex_flags: 0,
            hoisted_waves: Vec::new(),
        });
        let mut painted = vec![
            cherenkov::damage::Region::new((300, 400)),
            cherenkov::damage::Region::new((300, 400)),
            cherenkov::damage::Region::new((300, 400)),
        ];
        GpuCore::compute_part_painted(&frame, &mut painted, (300, 400));
        assert!(painted[0].is_empty());
        assert!(painted[1].is_empty());
        let rects: Vec<[u32; 4]> = painted[2]
            .rectangles()
            .iter()
            .map(|rect| rect.xywh().into())
            .collect();
        assert_eq!(rects, [[10, 5, 20, 10], [60, 200, 40, 12]]);
    }

    fn make_test_coverage_pass(
        has_analytic_path: bool,
        hoisted_shadow_count: u32,
        variant: ShaderVariant,
        gpu: Option<u32>,
    ) -> lower::Pass {
        lower::Pass {
            color_range: present::ColorRange::Standard,
            target: lower::Target::Part(0),
            clear: Some([0.0; 4]),
            ranges: vec![lower::DrawRange {
                instances: 0..1,
                source: None,
                image: None,
                mask: None,
                pipeline: lower::PipelineKind::SrcOver,
                variant,
                gpu,
            }],
            space: cherenkov::BlendSpace::Linear,
            region: [0, 0, 128, 128],
            backdrop_copy: None,
            capture: None,
            tier_ranges: [0..0, 0..0],
            has_opaque_interior: true,
            has_analytic_path,
            vertex_flags: 0,
            hoisted_waves: if hoisted_shadow_count > 0 {
                vec![lower::HoistedWave {
                    range_start: 0,
                    range_end: 1,
                    inst_start: 0,
                    shadow_count: hoisted_shadow_count,
                    simple_count: 1,
                }]
            } else {
                Vec::new()
            },
        }
    }

    fn apply_test_lazy_coverage(
        prepared: &mut FormatCells<[[Option<()>; 4]; 2]>,
        pass: &lower::Pass,
        format: wgpu::TextureFormat,
    ) -> FxHashSet<(usize, CoveragePhase, bool)> {
        let mut coverage = FxHashSet::default();
        collect_lazy_coverage(pass, format, &mut coverage);
        for &(format_i, phase, gpu) in &coverage {
            if coverage_slot_needs_prepare(&prepared[format_i], phase, gpu) {
                prepared[format_i][usize::from(gpu)][phase as usize] = Some(());
            }
        }
        coverage
    }

    #[test]
    fn wasm_lazy_coverage_prepares_missing_phases_for_working_and_scratch_formats() {
        // Mirrors wasm32 init: only WORKING_FORMAT simple Opaque and Partial are populated.
        let mut prepared = FormatCells::<[[Option<()>; 4]; 2]>::default();
        prepared[format_slot(WORKING_FORMAT)][0] = [Some(()), Some(()), None, None];
        let scratch_format = wgpu::TextureFormat::Rgba8Unorm;

        // 1. WORKING_FORMAT analytic coverage pass needs PartialAnalytic
        // without recreating already-initialized Opaque/Partial cells.
        let analytic_pass = make_test_coverage_pass(true, 0, ShaderVariant::Simple, None);
        assert!(!coverage_slot_needs_prepare(
            &prepared[format_slot(WORKING_FORMAT)],
            CoveragePhase::Opaque,
            false,
        ));
        assert!(!coverage_slot_needs_prepare(
            &prepared[format_slot(WORKING_FORMAT)],
            CoveragePhase::Partial,
            false,
        ));
        apply_test_lazy_coverage(&mut prepared, &analytic_pass, WORKING_FORMAT);
        assert!(
            prepared[format_slot(WORKING_FORMAT)][0][CoveragePhase::PartialAnalytic as usize]
                .is_some(),
            "WORKING_FORMAT PartialAnalytic pipeline must be prepared before encode"
        );
        assert!(
            prepared[format_slot(WORKING_FORMAT)][0][CoveragePhase::PartialShadow as usize]
                .is_none(),
            "analytic-only pass should not eagerly prepare PartialShadow"
        );

        // 2. WORKING_FORMAT hoisted-shadow coverage pass needs PartialShadow.
        let shadow_pass = make_test_coverage_pass(false, 1, ShaderVariant::Shadow, None);
        apply_test_lazy_coverage(&mut prepared, &shadow_pass, WORKING_FORMAT);
        assert!(
            prepared[format_slot(WORKING_FORMAT)][0][CoveragePhase::PartialShadow as usize]
                .is_some(),
            "WORKING_FORMAT PartialShadow pipeline must be prepared before encode"
        );

        // 3. scratch_format coverage pass needs Opaque and Partial when scratch != WORKING_FORMAT.
        let simple_pass = make_test_coverage_pass(false, 0, ShaderVariant::Simple, None);
        apply_test_lazy_coverage(&mut prepared, &simple_pass, scratch_format);
        assert!(
            prepared[format_slot(scratch_format)][0][CoveragePhase::Opaque as usize].is_some(),
            "scratch_format Opaque pipeline must be prepared before encode"
        );
        assert!(
            prepared[format_slot(scratch_format)][0][CoveragePhase::Partial as usize].is_some(),
            "scratch_format Partial pipeline must be prepared before encode"
        );

        // 4. GPU-routed coverage ranges prepare gpu=true Opaque and Partial.
        let gpu_pass = make_test_coverage_pass(false, 0, ShaderVariant::Simple, Some(0));
        apply_test_lazy_coverage(&mut prepared, &gpu_pass, WORKING_FORMAT);
        assert!(
            prepared[format_slot(WORKING_FORMAT)][1][CoveragePhase::Opaque as usize].is_some(),
            "gpu=true Opaque pipeline must be prepared before encode"
        );
        assert!(
            prepared[format_slot(WORKING_FORMAT)][1][CoveragePhase::Partial as usize].is_some(),
            "gpu=true Partial pipeline must be prepared before encode"
        );

        // 5. Non-coverage passes collect no coverage pipelines.
        let mut non_coverage_pass = make_test_coverage_pass(true, 0, ShaderVariant::Simple, None);
        non_coverage_pass.has_opaque_interior = false;
        let coverage = apply_test_lazy_coverage(&mut prepared, &non_coverage_pass, WORKING_FORMAT);
        assert!(coverage.is_empty());
    }
}
