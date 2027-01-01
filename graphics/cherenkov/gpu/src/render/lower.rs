//! Lowering: a surface's layer tree and display lists become one list of
//! instanced-quad passes.

use cherenkov::lowering::Realization;
use cherenkov::lowering::hidden::HiddenLayers;
use std::hash::{Hash, Hasher};
use std::mem::take;
use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use waterui_contract::contract_violation;

use super::MAX_PASS_INSTANCES;
use super::prepared::{ClipShape, Op, OutlineRef, PaintData, ResolvedPaint, box_shape};
use cherenkov::kurbo::{self, Affine, BezPath, PathEl, Point, Rect, Vec2};
use cherenkov::{
    BlendMode, BlendSpace, ContentShaderEffect, FillRule, GlyphRun, LayerId, LayerNode, ProducerId,
    RenderError, ShapeData, SurfaceTree, WorkingColor,
};

use crate::names;

use crate::render::GpuImage;
use crate::render::filter::{FilterKey, Registry};

use crate::render::glyph::{
    self, Atlas, FontData, MaskCell, PathEmit, PendingRaster, glyph_key, glyph_key_and_scale,
    use_bilinear_glyph,
};
use crate::render::gpu_cov::CoverageLimit;
use crate::render::instance::{
    BLEND_CODE_SHIFT, CompactGlyph, EFFECT_CONTENT, ELLIPSE_TIER16_MIN_AREA,
    ELLIPSE_TIER32_MIN_AREA, FLAG_BLEND_SRC, FLAG_HAS_CLIP, FLAG_HAS_INNER, FLAG_HAS_MASK,
    FLAG_MASK_TEXTURE, FLAG_PICTURE_TILE, FLAG_TEX_SRGB, FLAG_UNION, Globals, Instance,
    KIND_CONVEX, KIND_FILL, KIND_GLYPH, KIND_POLYGON, KIND_POLYLINE, KIND_REGION, KIND_SHADOW,
    KIND_SPAN, KIND_STROKE_DIST, KIND_STROKE_OFFSET, PAINT_BACKDROP, PAINT_IMAGE, PAINT_LINEAR,
    PAINT_PROJECTIVE, PAINT_RADIAL, PAINT_SOLID, PAINT_SWEEP, PAINT_TEXTURE, Shape, Stop, affine,
    blend_code, has_grad_stop, push_clip_stops, push_grad_stop,
};
use crate::render::path;
use crate::render::projective::{LocalKey, Placement};
use crate::render::raster;

/// The target a pass draws into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// The surface's render texture for engine part `n`: the whole surface
    /// is part 0, and every layer promoted to a system plane starts the
    /// next part above it (`render::planes`).
    Part(u32),
    /// Scratch texture at this isolation depth index.
    Scratch(usize),
    /// A backdrop group's capture texture for this region index.
    Backdrop { group: u64, region: u32 },
    /// A projective layer's local image, base level (#84).
    Projected(LocalKey),
    /// A recorded layer captured for the system compositor.
    Plane(LayerId),
}

/// The texture a draw range samples at bind group 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// Scratch texture at this isolation depth index.
    Scratch(usize),
    /// A backdrop group's capture texture for this region index.
    Backdrop { group: u64, region: u32 },
    /// A projective layer's local image with its mips (#84).
    Projected(LocalKey),
    /// A rendered `WORKING_FORMAT` GPU producer's current ring texture,
    /// composited directly without copying through an isolation scratch target.
    Producer(ProducerId),
}

/// The blend pipeline a draw range uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PipelineKind {
    /// Fixed-function source-over compositing.
    #[default]
    SrcOver,
    /// Write the fragment result unblended; blended composites do their
    /// compositing in the shader.
    Replace,
    /// A registered backdrop effect shader's pipeline: its raw id, and
    /// `replace` for a member composite that reads the backdrop copy
    /// and writes its result unblended.
    Effect {
        /// The shader's raw id.
        id: u64,
        /// Write the fragment result unblended.
        replace: bool,
    },
    /// A registered content effect shader's pipeline: its raw id, and
    /// `replace` for a cross-space composite that reads the backdrop copy
    /// and writes its result unblended.
    ContentEffect {
        /// The shader's raw id.
        id: u64,
        /// Write the fragment result unblended.
        replace: bool,
    },
    /// The projective composite (#84): source-over, `replace` for a
    /// blended composite that reads the backdrop copy itself, or the
    /// register-light isotropic 2D-affine fast path (`affine && !replace`).
    Projective { replace: bool, affine: bool },
}

/// The specialised fragment pipeline a range draws with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShaderVariant {
    /// Solid fills, spans, and glyphs: coverage + opacity + solid colour.
    #[default]
    Simple,
    /// The shadow kernel + solid colour.
    Shadow,
    /// Everything else: clips, masks, strokes, gradients, composites.
    Full,
    /// `Full` plus the backdrop union field: the module carries the
    /// member-record fold and its ownership weights.
    Union,
    /// `Full` with the gradient stop scan compiled to its upper-bound
    /// binary form: clips, masks and strokes keep every other Full
    /// behaviour; only the stop lookup differs.
    LongGradient,
    /// Everything but the union field — `LongGradient`'s stop search
    /// included — plus the GPU coverage cell buffer (issue #2543): the
    /// module reads a GPU-routed path's partial cells from the frame's
    /// cell-texel buffer. No range is lowered with it —
    /// [`DrawRange::module`] selects it for GPU-routed ranges, so the
    /// pipelines every other draw uses carry none of the cell-buffer code.
    Cell,
    /// GPU coverage with the ordinary solid-colour program.
    CellSimple,
    /// GPU coverage with the sharp-clip solid-cell program.
    CellGlyph,
    /// GPU coverage without source-image conversion or long-gradient code.
    CellFull,
    /// `Full` plus the per-tap conversion of source image texels: an
    /// image paint whose texture keeps its source encoding (non-zero
    /// `image_storage` source flags).
    Image,
    /// Solid atlas cells, spans and sharp fills under rectangular clips.
    Glyph,
    /// An unclipped source-over span sampling a rendered layer in its stored space.
    Composite,
    /// Source-over span under a sharp rectangle. Metal needs the clip-aware vertex path here.
    ClippedComposite,
    /// Unclipped, unmasked plain short-gradient fills and spans (`<= GRADIENT_LINEAR_STOPS`).
    Gradient,
}

/// A texture identity scoped to its resource owner.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImageSource {
    Registered(u64),
    Bitmap(super::bitmap::BitmapKey),
    /// The current frame a producer's bindings share
    /// (`cherenkov::GpuContent`), by `ProducerId`: the range draws the
    /// external pipeline against the producer's slot bind, not
    /// `image_tex`.
    Content(ProducerId),
    Shader(std::sync::Arc<super::paint::Key>),
}

/// One draw call's instance range and bound source texture.
#[derive(Clone, Debug)]
pub struct DrawRange {
    /// The source texture bound as group 1, `None` for the dummy texture.
    pub source: Option<Source>,
    /// The image texture bound for `PAINT_IMAGE` instances.
    pub image: Option<ImageSource>,
    /// The mask texture bound at group-1 binding 3, by key.
    pub mask: Option<u64>,
    /// The pipeline variant this range draws with.
    pub pipeline: PipelineKind,
    /// The fragment-shader variant this range draws with.
    pub variant: ShaderVariant,
    /// Range into the frame's instance buffer.
    pub instances: Range<u32>,
    /// For a GPU-routed path (issue #2543): its applied compute record
    /// index. The range carries no CPU-side instances; the coverage
    /// kernels write its spans and cells into the instance buffer's
    /// tail and the draw reads its indirect arguments.
    pub gpu: Option<u32>,
}

impl DrawRange {
    /// The engine module the range's pipeline is built from: its
    /// `variant`, with GPU coverage reads added for a GPU-routed range.
    /// Ordinary paints retain their specialization; rich paints use `Cell`.
    pub const fn module(&self) -> ShaderVariant {
        match (self.gpu, self.variant) {
            (Some(_), ShaderVariant::Union) | (None, _) => self.variant,
            (Some(_), ShaderVariant::Simple) => ShaderVariant::CellSimple,
            (Some(_), ShaderVariant::Glyph) => ShaderVariant::CellGlyph,
            (Some(_), ShaderVariant::Full) => ShaderVariant::CellFull,
            (Some(_), _) => ShaderVariant::Cell,
        }
    }
}

/// One render pass.
#[derive(Clone, Debug)]
pub struct Pass {
    /// Range of directly drawn content; sampled images are resolved by the planner.
    pub color_range: super::present::ColorRange,
    /// What it draws into.
    pub target: Target,
    /// Clear colour; `None` loads the previous contents.
    pub clear: Option<[f32; 4]>,
    /// Draw calls.
    pub ranges: Vec<DrawRange>,
    /// The space the target's premultiplied pixels are stored in: the
    /// pass writes and blends in it. `Linear` everywhere except an
    /// isolate scratch for a declared [`cherenkov::BlendSpace::SrgbEncoded`]
    /// group, or a capture of one.
    pub space: cherenkov::BlendSpace,
    /// Device-space `(x, y, w, h)` of the target this pass covers: the
    /// whole surface for [`Target::Part`], the tight union bbox of its
    /// content for [`Target::Scratch`].
    pub region: [u32; 4],
    /// When set, the target's region is copied into the backdrop texture
    /// before this pass begins — the blend composite reads it explicitly.
    pub backdrop_copy: Option<[u32; 4]>,
    /// When set, `region` is copied from `copy_from` into the group's
    /// capture texture before this pass draws — only on
    /// [`Target::Backdrop`] passes.
    pub capture: Option<Capture>,
    /// Instance spans appended after `ranges` holding [`KIND_POLYGON`]
    /// interiors: an ellipse's opaque interior at 16 or 32 sides instead
    /// of the inscribed octagon. Filled only when the pass qualifies for
    /// coverage order; the opaque phase draws them at the tier's vertex
    /// count after the painter ranges.
    pub tier_ranges: [Range<u32>; 2],
    /// Whether this pass contains at least one opaque solid interior eligible
    /// for early-Z depth prepass (`coverage_order`). Passes with only glyphs
    /// or translucent draws skip the depth attachment and opaque phase.
    pub has_opaque_interior: bool,
    /// Whether this pass contains analytic [`KIND_CONVEX`] or [`KIND_POLYLINE`]
    /// draws that read instance vertices from storage (requiring `fs_partial`
    /// in coverage order or `fs_full` otherwise, never `fs_simple`).
    pub has_analytic_path: bool,
    /// Bitmask of 8-vertex strip needs in coverage order: bit 0 = outset hull
    /// (`vs_partial_analytic`), bit 1 = >4-vertex opaque polygon (`vs_opaque`).
    pub vertex_flags: u8,
    /// When non-empty, the pass's interleaved `ShaderVariant::Shadow` and
    /// `ShaderVariant::Simple` ranges partition into greedy disjoint waves:
    /// within each wave, every `Shadow` range is disjoint from every earlier
    /// `Simple` range in that wave, so upload emits the wave's `Shadow`
    /// instances first followed by its `Simple` instances, and `encode_surface`
    /// draws the wave's partial phase in at most 2 dispatches.
    pub hoisted_waves: Vec<HoistedWave>,
}

/// One wave of hoisted `ShaderVariant::Shadow` + `ShaderVariant::Simple` ranges
/// within a coverage-order pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoistedWave {
    /// Start index into `Pass::ranges`.
    pub range_start: u32,
    /// Exclusive end index into `Pass::ranges`.
    pub range_end: u32,
    /// First instance index in this wave (`ranges[range_start].instances.start`).
    pub inst_start: u32,
    /// Total `ShaderVariant::Shadow` instances emitted at the start of this wave.
    pub shadow_count: u32,
    /// Total `ShaderVariant::Simple` instances emitted immediately after `shadow_count`.
    pub simple_count: u32,
}

pub const PASS_OUTSET_HULL: u8 = 1;
pub const PASS_OPAQUE_POLYGON: u8 = 2;
/// Internal `OpenPass::vertex_flags` bit: pass contains an opaque `KIND_SPAN`.
const OPEN_HAS_OPAQUE_SPAN: u8 = 4;
/// Internal `OpenPass::vertex_flags` bit: pass contains a GPU-routed path draw.
const OPEN_HAS_GPU_PATH: u8 = 8;
/// Pass contains a `KIND_FILL` with rounded corners or a non-axis-aligned
/// transform, requiring full `shape_coverage` / `corner_coverage`.
pub const PASS_GENERAL_SHAPE: u8 = 16;
/// Internal `OpenPass` flag: the open pass's attachment extent is strictly
/// bounded by `[0, width] × [0, height]` so off-viewport leaves can be culled.
const OPEN_CULLABLE: u8 = 32;

/// A backdrop capture's copy source, on a [`Target::Backdrop`] pass.
#[derive(Clone, Copy, Debug)]
pub struct Capture {
    /// The group's raw id.
    pub group: u64,
    /// The capture's index in the group's region list.
    pub region: u32,
    /// The nearest semantic isolation's target: [`Target::Part`] or a
    /// [`Target::Scratch`] whose region is guaranteed the full surface.
    pub copy_from: Target,
    /// A reduced-scale capture's resolve; `None` copies the region 1:1.
    pub resolve: Option<Resolve>,
    /// The group's capture level count `n`: the pass reduces its region
    /// into `n − 1` deeper levels after its draws and filter.
    pub levels: u32,
}

/// A resolved capture (`resolve.wgsl`) — one at reduced scale, or one
/// whose group's working space is unlike the pass's: the pass's `region`
/// is on the capture grid, and the device pixels under it, moved into
/// `space`, resolve into it. With no draw ranges the resolve reads
/// `copy_from` directly; with looked-through composites to apply first,
/// `device` is copied 1:1 into the surface's shared staging texture, the
/// composites draw there in the pass's space, and the resolve reads it.
#[derive(Clone, Copy, Debug)]
pub struct Resolve {
    /// The capture scale `s`: below 1, or 1 for a capture resolved only
    /// to move it into `space`.
    pub scale: f32,
    /// The space the capture stores: the group's working space
    /// (`BackdropSpec::member_blend_space`).
    pub space: cherenkov::BlendSpace,
    /// The device rect `(x, y, w, h)` the region's texels cover, clipped
    /// to `extent`.
    pub device: [u32; 4],
    /// The device extent of the walk's raster: texel spans clip to it.
    pub extent: [u32; 2],
}

/// Frame instance storage that can write directly into a persistently mapped
/// UMA GPU upload slot (`DirectUploads`) on single-surface frames, eliminating
/// the per-frame `Vec<Instance>` -> GPU buffer copy. Falls back seamlessly to
/// an owned `Vec<Instance>` whenever unattached or when capacity is exceeded.
#[derive(Debug)]
pub struct InstanceBuf {
    /// Active writable buffer pointer: points to `vec`'s allocation when
    /// `!direct`, or to the attached UMA GPU upload slot when `direct`.
    ptr: std::ptr::NonNull<Instance>,
    len: usize,
    /// Effective fast-path capacity: equals `real_cap` normally, or `0` while
    /// `capture_first` is armed so the first `push` traps into `push_slow`.
    cap: usize,
    real_cap: usize,
    vec: Vec<Instance>,
    direct: bool,
    direct_read: std::cell::Cell<bool>,
    /// Minimum slot count that caused an attached direct GPU buffer to overflow
    /// during this frame (0 if no direct overflow occurred).
    direct_overflow_need: usize,
    capture_first: bool,
    captured_first: Option<Instance>,
    captured_first_sig: Option<std::num::NonZeroU64>,
    captured_first_kind: u32,
}

// SAFETY: `ptr` points either to `vec`'s owned allocation or to an exclusively
// acquired, GPU-idle persistent UMA slot for the duration of a single-surface
// frame lowering and is detached before submission.
unsafe impl Send for InstanceBuf {}

impl Default for InstanceBuf {
    #[inline]
    fn default() -> Self {
        Self {
            ptr: std::ptr::NonNull::dangling(),
            len: 0,
            cap: 0,
            real_cap: 0,
            vec: Vec::new(),
            direct: false,
            direct_read: std::cell::Cell::new(false),
            direct_overflow_need: 0,
            capture_first: false,
            captured_first: None,
            captured_first_sig: None,
            captured_first_kind: 0,
        }
    }
}

impl InstanceBuf {
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        let mut vec = Vec::with_capacity(capacity);
        let real_cap = vec.capacity();
        // SAFETY: `Vec::as_mut_ptr` is always non-null and properly aligned.
        let ptr = unsafe { std::ptr::NonNull::new_unchecked(vec.as_mut_ptr()) };
        Self {
            ptr,
            len: 0,
            cap: real_cap,
            real_cap,
            vec,
            direct: false,
            direct_read: std::cell::Cell::new(false),
            direct_overflow_need: 0,
            capture_first: false,
            captured_first: None,
            captured_first_sig: None,
            captured_first_kind: 0,
        }
    }

    #[inline]
    const fn sync_vec_ptr(&mut self) {
        // SAFETY: `Vec::as_mut_ptr` is always non-null and properly aligned.
        self.ptr = unsafe { std::ptr::NonNull::new_unchecked(self.vec.as_mut_ptr()) };
        self.real_cap = self.vec.capacity();
        self.cap = if self.capture_first { 0 } else { self.real_cap };
    }

    /// Attaches a persistently mapped GPU instance buffer for zero-copy
    /// emission.
    ///
    /// # Safety
    /// `ptr` must remain valid, properly aligned for [`Instance`], and
    /// exclusively writable for `cap` [`Instance`] slots until
    /// [`Self::detach_direct`] is called.
    pub unsafe fn attach_direct(&mut self, ptr: std::ptr::NonNull<Instance>, cap: usize) {
        if !self.direct {
            self.vec.clear();
        }
        self.ptr = ptr;
        self.len = 0;
        self.cap = cap;
        self.real_cap = cap;
        self.direct = true;
        self.direct_read.set(false);
        self.direct_overflow_need = 0;
        self.capture_first = false;
        self.captured_first = None;
        self.captured_first_sig = None;
    }

    /// Detaches any active direct GPU slot pointer.
    pub fn detach_direct(&mut self) {
        self.direct = false;
        self.len = 0;
        self.direct_overflow_need = 0;
        self.capture_first = false;
        self.captured_first = None;
        self.captured_first_sig = None;
        self.vec.clear();
        self.sync_vec_ptr();
    }

    /// Arms capture of the next command's first emitted [`Instance`] when
    /// writing directly into GPU memory, so command damage diffing never reads
    /// back from write-combined storage.
    #[inline]
    pub const fn arm_command_first(&mut self) {
        if self.direct {
            self.capture_first = true;
            self.captured_first = None;
            self.captured_first_sig = None;
            self.cap = 0;
        }
    }

    /// Whether direct-write first-instance capture is currently armed.
    #[inline]
    pub const fn is_capturing_first(&self) -> bool {
        self.capture_first
    }

    /// Records the first emitted [`Instance`] from a direct batch write if
    /// capture is armed.
    #[inline]
    pub const fn record_first_if_armed(&mut self, value: &Instance) {
        if self.capture_first {
            self.captured_first = Some(*value);
            self.captured_first_kind = value.meta[0];
            self.capture_first = false;
            self.cap = self.real_cap;
        }
    }

    /// Records the precomputed damage signature and `meta[0]` kind of a
    /// command's first emitted [`Instance`] without copying all 176 bytes.
    #[inline]
    pub const fn record_first_sig_if_armed(
        &mut self,
        sig: Option<std::num::NonZeroU64>,
        kind: u32,
    ) {
        if self.capture_first {
            self.captured_first_sig = sig;
            self.captured_first_kind = kind;
            self.capture_first = false;
            self.cap = self.real_cap;
        }
    }

    /// Returns the captured damage signature of the command that just lowered
    /// (only populated when writing directly into a GPU slot).
    #[inline]
    pub fn take_captured_first_sig(&mut self, stops: &[Stop]) -> Option<std::num::NonZeroU64> {
        if self.direct {
            self.capture_first = false;
            self.cap = self.real_cap;
            if let Some(sig) = self.captured_first_sig.take() {
                return Some(sig);
            }
            self.captured_first
                .as_ref()
                .filter(|inst| inst.meta[3] & (FLAG_HAS_CLIP << 24) == 0)
                .map(|inst| super::damage::instance_signature(inst, stops))
        } else {
            None
        }
    }

    /// Returns the `meta[0]` kind of the instance at `first_instance` if any
    /// were emitted since `first_instance`, using the CPU-cached first kind
    /// when direct-attached to avoid reading back from uncached GPU memory.
    #[inline]
    pub fn peek_first_kind(&self, first_instance: usize) -> Option<u32> {
        if first_instance >= self.len {
            return None;
        }
        if self.direct && (self.captured_first_sig.is_some() || self.captured_first.is_some()) {
            return Some(self.captured_first_kind);
        }
        Some(self[first_instance].meta[0])
    }

    /// Whether emitted instances currently live directly in the attached GPU
    /// upload slot (no overflow materialization occurred).
    #[inline]
    pub const fn is_direct(&self) -> bool {
        self.direct
    }

    /// Whether any code read back from the attached direct GPU buffer during
    /// this frame.
    #[inline]
    pub const fn was_direct_read(&self) -> bool {
        self.direct_read.get()
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.vec.capacity()
    }

    /// Remaining writable slots in the active buffer (direct GPU slot or CPU
    /// `Vec`) before a [`Self::reserve`] call must grow/materialize.
    #[inline]
    pub const fn remaining_capacity(&self) -> usize {
        self.real_cap - self.len
    }

    /// Minimum slot count required when an attached direct GPU slot overflowed
    /// during this frame (`0` if the frame stayed direct or was never attached).
    #[inline]
    pub const fn direct_overflow_need(&self) -> usize {
        self.direct_overflow_need
    }

    /// Clears the logical length while keeping any attached direct slot ready
    /// for this frame's emission.
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
        self.direct_read.set(false);
        self.direct_overflow_need = 0;
    }

    #[inline]
    pub const fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.len = len;
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) {
        const {
            assert!(!std::mem::needs_drop::<Instance>());
        }
        let need = self.len.saturating_add(additional);
        if self.direct {
            let len = self.len;
            self.direct_overflow_need = self.direct_overflow_need.max(need);
            self.vec.clear();
            self.vec.reserve(need);
            if len > 0 {
                // SAFETY: `ptr[..len]` was initialized before materializing.
                let slice = unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len) };
                self.vec.extend_from_slice(slice);
            }
            self.direct = false;
        } else {
            if self.direct_overflow_need > 0 {
                self.direct_overflow_need = self.direct_overflow_need.max(need);
            }
            // SAFETY: `ptr[..len]` is `self.vec`'s own buffer and initialized.
            unsafe {
                self.vec.set_len(self.len);
            }
            self.vec.reserve(additional);
        }
        self.sync_vec_ptr();
    }

    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, value: &Instance) {
        if self.capture_first {
            self.captured_first = Some(*value);
            self.captured_first_kind = value.meta[0];
            self.capture_first = false;
            self.cap = self.real_cap;
            if self.len < self.cap {
                // SAFETY: `len < cap <= real_cap`.
                unsafe {
                    std::ptr::copy_nonoverlapping(value, self.ptr.as_ptr().add(self.len), 1);
                }
                self.len += 1;
                return;
            }
        }
        self.grow(1);
        // SAFETY: `grow(1)` ensured `len < real_cap`.
        unsafe {
            std::ptr::copy_nonoverlapping(value, self.ptr.as_ptr().add(self.len), 1);
        }
        self.len += 1;
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if self.real_cap - self.len < additional {
            self.grow(additional);
        }
    }

    /// Pre-reserves heap capacity when writing into the CPU `Vec` fallback,
    /// without forcing an attached fixed-size direct GPU slot to overflow and
    /// read back from write-combined memory on an unculled estimate.
    #[inline]
    pub fn reserve_hint(&mut self, additional: usize) {
        if !self.direct {
            self.reserve(additional);
        }
    }

    #[inline]
    pub fn push(&mut self, value: Instance) {
        if self.len < self.cap {
            // SAFETY: `len < cap <= real_cap` within the active buffer.
            unsafe {
                self.ptr.as_ptr().add(self.len).write(value);
            }
            self.len += 1;
            return;
        }
        self.push_slow(&value);
    }

    #[inline]
    pub fn push_ref(&mut self, value: &Instance) {
        if self.len < self.cap {
            // SAFETY: `len < cap <= real_cap` within the active buffer.
            unsafe {
                std::ptr::copy_nonoverlapping(value, self.ptr.as_ptr().add(self.len), 1);
            }
            self.len += 1;
            return;
        }
        self.push_slow(value);
    }

    /// Raw pointer to the first uninitialized spare slot at `self.len()`.
    #[inline]
    pub const fn spare_ptr(&mut self) -> *mut Instance {
        // SAFETY: `len <= real_cap` so `ptr.add(len)` is within or one past the allocation.
        unsafe { self.ptr.as_ptr().add(self.len) }
    }

    #[inline]
    pub const fn spare_capacity_mut(&mut self) -> &mut [std::mem::MaybeUninit<Instance>] {
        let rem = self.real_cap - self.len;
        // SAFETY: `ptr[len..real_cap]` is writable uninit space.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.ptr
                    .as_ptr()
                    .add(self.len)
                    .cast::<std::mem::MaybeUninit<Instance>>(),
                rem,
            )
        }
    }

    /// Sets the logical length after writing into [`Self::spare_capacity_mut`]
    /// or [`Self::spare_ptr`].
    ///
    /// # Safety
    /// Same safety contract as [`Vec::set_len`]: `new_len` must not exceed the
    /// active buffer capacity and elements `..new_len` must be initialized.
    #[inline]
    pub const unsafe fn set_len(&mut self, new_len: usize) {
        debug_assert!(new_len <= self.real_cap);
        self.len = new_len;
    }

    #[inline]
    pub fn extend<I: IntoIterator<Item = Instance>>(&mut self, iter: I) {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        self.reserve(lower);
        for item in iter {
            self.push(item);
        }
    }

    #[inline]
    pub const fn capture_first_from(&mut self, first: &Instance) {
        if self.capture_first {
            self.captured_first = Some(*first);
            self.capture_first = false;
            self.cap = self.real_cap;
        }
    }

    #[inline]
    pub fn extend_from_slice(&mut self, other: &[Instance]) {
        if self.capture_first
            && let Some(&first) = other.first()
        {
            self.captured_first = Some(first);
            self.capture_first = false;
            self.cap = self.real_cap;
        }
        self.reserve(other.len());
        // SAFETY: `reserve` guaranteed `len + other.len() <= real_cap`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                other.as_ptr(),
                self.ptr.as_ptr().add(self.len),
                other.len(),
            );
        }
        self.len += other.len();
    }

    #[inline]
    pub fn resize(&mut self, new_len: usize, value: Instance) {
        if new_len <= self.len {
            self.len = new_len;
            return;
        }
        let add = new_len - self.len;
        if self.capture_first {
            self.captured_first = Some(value);
            self.capture_first = false;
            self.cap = self.real_cap;
        }
        self.reserve(add);
        for i in 0..add {
            // SAFETY: `reserve` guaranteed `len + add <= real_cap`.
            unsafe {
                self.ptr.as_ptr().add(self.len + i).write(value);
            }
        }
        self.len = new_len;
    }

    /// Write-only patch of an already-emitted instance's `uv[0..2]` (atlas
    /// origin) without reading back from write-combined direct GPU storage.
    #[inline]
    pub fn patch_uv_xy(&mut self, index: usize, x: f32, y: f32) {
        assert!(index < self.len, "instance index out of bounds");
        // SAFETY: `index < self.len <= self.real_cap` and `&mut self` grants
        // exclusive write access to `uv[0..2]` without reading back.
        unsafe {
            let slot = self.ptr.as_ptr().add(index);
            std::ptr::addr_of_mut!((*slot).uv[0]).write(x);
            std::ptr::addr_of_mut!((*slot).uv[1]).write(y);
        }
    }

    /// Write-only patch of an already-emitted instance's `uv[2..4]` (mask
    /// atlas origin) without reading back from write-combined direct GPU storage.
    #[inline]
    pub fn patch_uv_zw(&mut self, index: usize, origin: [f32; 2]) {
        assert!(index < self.len, "instance index out of bounds");
        // SAFETY: `index < self.len <= self.real_cap` and `&mut self` grants
        // exclusive write access to `uv[2..4]` without reading back.
        unsafe {
            let slot = self.ptr.as_ptr().add(index);
            std::ptr::addr_of_mut!((*slot).uv[2]).write(origin[0]);
            std::ptr::addr_of_mut!((*slot).uv[3]).write(origin[1]);
        }
    }

    /// Write-only patch of an already-emitted instance's `meta[3]` without
    /// reading back from write-combined direct GPU storage.
    #[inline]
    pub fn patch_meta3(&mut self, index: usize, value: u32) {
        assert!(index < self.len, "instance index out of bounds");
        // SAFETY: `index < self.len <= self.real_cap` and `&mut self` grants
        // exclusive write access to `meta[3]` without reading back.
        unsafe {
            let slot = self.ptr.as_ptr().add(index);
            std::ptr::addr_of_mut!((*slot).meta[3]).write(value);
        }
    }

    pub fn shrink_to_fit(&mut self) {
        if self.direct {
            self.vec.shrink_to_fit();
        } else {
            // SAFETY: `ptr[..len]` is `self.vec`'s own buffer and initialized.
            unsafe {
                self.vec.set_len(self.len);
            }
            self.vec.shrink_to_fit();
            self.sync_vec_ptr();
        }
    }
}

impl std::ops::Deref for InstanceBuf {
    type Target = [Instance];

    #[inline]
    fn deref(&self) -> &[Instance] {
        if self.direct && self.len > 0 {
            self.direct_read.set(true);
        }
        // SAFETY: `ptr` is non-null, properly aligned, and initialized for `..len`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl std::ops::DerefMut for InstanceBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Instance] {
        if self.direct && self.len > 0 {
            self.direct_read.set(true);
        }
        // SAFETY: `ptr` is non-null, properly aligned, initialized for `..len`,
        // and exclusively borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl<'a> IntoIterator for &'a InstanceBuf {
    type Item = &'a Instance;
    type IntoIter = std::slice::Iter<'a, Instance>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut InstanceBuf {
    type Item = &'a mut Instance;
    type IntoIter = std::slice::IterMut<'a, Instance>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl From<Vec<Instance>> for InstanceBuf {
    #[inline]
    fn from(mut vec: Vec<Instance>) -> Self {
        let len = vec.len();
        let real_cap = vec.capacity();
        // SAFETY: `Vec::as_mut_ptr` is always non-null and properly aligned.
        let ptr = unsafe { std::ptr::NonNull::new_unchecked(vec.as_mut_ptr()) };
        Self {
            ptr,
            len,
            cap: real_cap,
            real_cap,
            vec,
            direct: false,
            direct_read: std::cell::Cell::new(false),
            direct_overflow_need: 0,
            capture_first: false,
            captured_first: None,
            captured_first_sig: None,
            captured_first_kind: 0,
        }
    }
}

impl FromIterator<Instance> for InstanceBuf {
    #[inline]
    fn from_iter<I: IntoIterator<Item = Instance>>(iter: I) -> Self {
        Self::from(Vec::from_iter(iter))
    }
}

/// Compact 32-byte solid-glyph storage for single-pass pure-glyph frames.
/// Writes directly into an attached persistently mapped UMA slot when
/// `direct`, or into an owned `Vec<CompactGlyph>` otherwise.
#[derive(Debug)]
pub struct CompactGlyphBuf {
    ptr: std::ptr::NonNull<CompactGlyph>,
    len: usize,
    cap: usize,
    vec: Vec<CompactGlyph>,
    direct: bool,
    active: bool,
    capture_first: bool,
    captured_first_sig: Option<std::num::NonZeroU64>,
}

// SAFETY: `ptr` points either to `vec`'s owned allocation or to an exclusively
// acquired GPU-idle persistent UMA slot for the duration of frame lowering and
// is detached before submission.
unsafe impl Send for CompactGlyphBuf {}

impl Default for CompactGlyphBuf {
    #[inline]
    fn default() -> Self {
        Self {
            ptr: std::ptr::NonNull::dangling(),
            len: 0,
            cap: 0,
            vec: Vec::new(),
            direct: false,
            active: false,
            capture_first: false,
            captured_first_sig: None,
        }
    }
}

impl CompactGlyphBuf {
    #[inline]
    const fn sync_vec_ptr(&mut self) {
        // SAFETY: `Vec::as_mut_ptr` is always non-null and properly aligned.
        self.ptr = unsafe { std::ptr::NonNull::new_unchecked(self.vec.as_mut_ptr()) };
        self.cap = self.vec.capacity();
    }

    /// Attaches a persistently mapped GPU slot for zero-copy 32-byte glyph
    /// emission.
    ///
    /// # Safety
    /// `ptr` must remain valid, aligned for [`CompactGlyph`], and exclusively
    /// writable for `cap` slots until [`Self::detach`] is called.
    #[cfg(not(target_arch = "wasm32"))]
    pub const unsafe fn attach_direct(&mut self, ptr: std::ptr::NonNull<CompactGlyph>, cap: usize) {
        self.ptr = ptr;
        self.len = 0;
        self.cap = cap;
        self.direct = true;
        self.active = true;
        self.capture_first = false;
        self.captured_first_sig = None;
    }

    /// Activates CPU-staged compact glyph emission into `self.vec`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn activate_vec(&mut self, capacity: usize) {
        self.vec.clear();
        self.vec.reserve(capacity);
        self.len = 0;
        self.direct = false;
        self.active = true;
        self.capture_first = false;
        self.captured_first_sig = None;
        self.sync_vec_ptr();
    }

    /// Detaches any active GPU slot and deactivates compact glyph mode.
    pub fn detach(&mut self) {
        self.direct = false;
        self.active = false;
        self.len = 0;
        self.capture_first = false;
        self.captured_first_sig = None;
        self.vec.clear();
        self.sync_vec_ptr();
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub const fn is_direct(&self) -> bool {
        self.direct
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn clear(&mut self) {
        self.len = 0;
        self.capture_first = false;
        self.captured_first_sig = None;
    }

    #[inline]
    pub const fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.len = len;
        }
    }

    #[inline]
    pub const fn arm_command_first(&mut self) {
        if self.active {
            self.capture_first = true;
            self.captured_first_sig = None;
        }
    }

    #[inline]
    pub const fn is_capturing_first(&self) -> bool {
        self.capture_first
    }

    #[inline]
    pub const fn record_first_sig_if_armed(&mut self, sig: std::num::NonZeroU64) {
        if self.capture_first {
            self.captured_first_sig = Some(sig);
            self.capture_first = false;
        }
    }

    #[inline]
    pub const fn take_captured_first_sig(&mut self) -> Option<std::num::NonZeroU64> {
        if self.active {
            self.capture_first = false;
            self.captured_first_sig.take()
        } else {
            None
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) {
        const {
            assert!(!std::mem::needs_drop::<CompactGlyph>());
        }
        if self.direct {
            let len = self.len;
            self.vec.clear();
            self.vec.reserve(len.saturating_add(additional));
            if len > 0 {
                // SAFETY: `ptr[..len]` was initialized before spilling.
                let slice = unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len) };
                self.vec.extend_from_slice(slice);
            }
            self.direct = false;
        } else {
            // SAFETY: `ptr[..len]` is `self.vec`'s own buffer and initialized.
            unsafe {
                self.vec.set_len(self.len);
            }
            self.vec.reserve(additional);
        }
        self.sync_vec_ptr();
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if self.cap - self.len < additional {
            self.grow(additional);
        }
    }

    #[inline]
    pub fn push(&mut self, value: CompactGlyph) {
        if self.len >= self.cap {
            self.grow(1);
        }
        // SAFETY: `len < cap` within active buffer.
        unsafe {
            self.ptr.as_ptr().add(self.len).write(value);
        }
        self.len += 1;
    }

    #[inline]
    pub const fn spare_ptr(&mut self) -> *mut CompactGlyph {
        // SAFETY: `len <= cap` so `ptr.add(len)` is within or one past the allocation.
        unsafe { self.ptr.as_ptr().add(self.len) }
    }

    /// # Safety
    /// `new_len <= cap` and slots `..new_len` are initialized.
    #[inline]
    pub const unsafe fn set_len(&mut self, new_len: usize) {
        debug_assert!(new_len <= self.cap);
        self.len = new_len;
    }

    /// Write-only patch of an already-emitted compact glyph's `atlas_xy`
    /// (`x | (y << 16)`), without reading back from direct GPU storage.
    #[inline]
    pub fn patch_xy(&mut self, index: usize, x: u16, y: u16) {
        assert!(index < self.len, "compact glyph index out of bounds");
        let packed = u32::from(x) | (u32::from(y) << 16);
        // SAFETY: `index < self.len <= self.cap` and `&mut self` grants exclusive write access.
        unsafe {
            let slot = self.ptr.as_ptr().add(index);
            std::ptr::addr_of_mut!((*slot).atlas_xy).write(packed);
        }
    }

    #[inline]
    pub const fn as_slice(&self) -> &[CompactGlyph] {
        // SAFETY: `ptr` is initialized for `..len`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub fn shrink_to_fit(&mut self) {
        if self.direct {
            self.vec.shrink_to_fit();
        } else {
            // SAFETY: `ptr[..len]` is `self.vec`'s own buffer.
            unsafe {
                self.vec.set_len(self.len);
            }
            self.vec.shrink_to_fit();
            self.sync_vec_ptr();
        }
    }
}

/// CPU-cached snapshot of an opaque ellipse promoted to a 16- or 32-gon
/// interior tier, avoiding readback from direct write-combined GPU storage when
/// the coverage-order pass closes.
#[derive(Clone, Copy)]
struct TierPromotion {
    src_index: u32,
    tier: u32,
    orig_meta3: u32,
    affine: [f32; 8],
    bounds: [f32; 4],
    shape: Shape,
    color: [f32; 4],
    params: [f32; 4],
}

/// A lowered frame.
#[derive(Default)]
pub struct Frame {
    /// Command identities and spans, retained separately from geometry caches.
    pub commands: Vec<super::damage::Command>,
    pub command_sources: Vec<super::damage::CommandSource>,
    revision: u64,
    /// Instance data.
    pub instances: InstanceBuf,
    /// Compact 32-byte glyph data for single-pass pure-glyph frames.
    pub compact_glyphs: CompactGlyphBuf,
    /// Number of unclipped solid-paint unscaled outline glyphs emitted into
    /// `instances` on a frame where `compact_glyphs` was not yet active. Equal
    /// to `instances.len()` iff every draw in the frame was eligible for
    /// `CompactGlyph`.
    pub compact_glyph_candidates: usize,
    /// Gradient stops.
    pub stops: Vec<Stop>,
    /// Passes in submission order.
    pub passes: Vec<Pass>,
    /// Producer bindings drawn this frame, composited in-engine or
    /// promoted to a plane: `(producer, requested size)`, one entry per
    /// drawn binding — a producer can appear once per binding.
    pub content: Vec<(ProducerId, (u32, u32))>,
    /// Producers whose current frame composed on this frame, in paint
    /// order — rendered and submitted alike.
    pub external: Vec<ProducerId>,
    pub filters: Vec<(usize, FilterKey)>,
    /// Layer-local-to-target transforms for passes whose layer filter runs in
    /// [`cherenkov::FilterSpace::Local`], keyed by pass index.
    pub filter_transforms: Vec<(usize, Affine)>,
    /// Declared `(width, height)` output dimensions for filtered passes
    /// (`(pass_index, (output_width, output_height))`), resolved before
    /// execution planning and allocation.
    pub filter_outputs: Vec<(usize, (u32, u32))>,
    /// Filtered isolations (and enclosing scratch scopes) in post-order,
    /// used to propagate `Effect::output_size` across lowering and
    /// reactive filter redraws.
    pub filter_scopes: Vec<FilterScope>,
    pub shadows: Vec<(usize, super::shadow::Parameters)>,
    /// Local images whose mip chains build after the pass at the index:
    /// the last pass of their realization.
    pub mips: Vec<(usize, LocalKey)>,
    /// Capture passes of groups keeping more than one level, with the
    /// group's level count `n`: the pass at the index reduces its region
    /// into `n − 1` pyramid levels, one globals slot each.
    pub reduces: Vec<(usize, u32)>,
    /// CPU-cached snapshots of live painter-order instances whose opaque
    /// interior is promoted to a wider polygon, in increasing index.
    /// Appended as [`KIND_POLYGON`] slots when their pass closes in
    /// coverage order without reading back from `instances`. One buffer for
    /// the frame: passes close in emission order, so an entry always belongs
    /// to the open pass.
    tier_scratch: Vec<TierPromotion>,
    /// Reusable scratch buffer for `compute_hoisted_waves` so shadow
    /// hoisting never allocates per frame.
    hoist_simple_bboxes: Vec<[f32; 4]>,
    /// Recycled `Pass::ranges` buffers so steady-state frames avoid per-pass
    /// `Vec<DrawRange>` allocation and free churn.
    ranges_pool: Vec<Vec<DrawRange>>,
    open: Option<OpenPass>,
}

#[derive(Clone)]
struct OpenPass {
    color_range: super::present::ColorRange,
    target: Target,
    clear: Option<[f32; 4]>,
    /// The target's storage space, resolved when the pass opened.
    space: cherenkov::BlendSpace,
    source: Option<Source>,
    image: Option<ImageSource>,
    /// The mask texture bound at group-1 binding 3, by key.
    mask: Option<u64>,
    pipeline: PipelineKind,
    variant: ShaderVariant,
    backdrop_copy: Option<[u32; 4]>,
    capture: Option<Capture>,
    ranges: Vec<DrawRange>,
    seg_start: u32,
    /// Whether the pass can still draw in coverage order: a `Part`
    /// target whose every pushed range is the simple src-over pipeline
    /// with no bound source, image or mask. Only such a pass scans its
    /// instances for interior tiers at close.
    maybe_coverage: bool,
    /// Whether any instance emitted into this pass has an opaque solid
    /// interior (`KIND_FILL`, `KIND_SPAN`, `KIND_REGION`, or `KIND_CONVEX`).
    has_opaque_interior: bool,
    /// Accumulated device-space area of opaque solid interiors in this pass.
    opaque_area: f32,
    /// Whether any instance emitted into this pass is `KIND_CONVEX` or
    /// `KIND_POLYLINE`.
    has_analytic_path: bool,
    /// Bitmask of `PASS_OUTSET_HULL`, `PASS_OPAQUE_POLYGON`,
    /// `OPEN_HAS_OPAQUE_SPAN`, `OPEN_HAS_GPU_PATH`, `PASS_GENERAL_SHAPE`,
    /// and `OPEN_CULLABLE`.
    vertex_flags: u8,
}

/// A leaf or stream can append ranges and change their classification, but
/// cannot close the pass or edit earlier ranges. Keep that prefix in place.
struct PassCheckpoint {
    ranges: usize,
    seg_start: u32,
    variant: ShaderVariant,
    color_range: super::present::ColorRange,
    has_opaque_interior: bool,
    opaque_area: f32,
    has_analytic_path: bool,
    vertex_flags: u8,
    maybe_coverage: bool,
}

impl OpenPass {
    const fn checkpoint(&self) -> PassCheckpoint {
        PassCheckpoint {
            ranges: self.ranges.len(),
            seg_start: self.seg_start,
            variant: self.variant,
            color_range: self.color_range,
            has_opaque_interior: self.has_opaque_interior,
            opaque_area: self.opaque_area,
            has_analytic_path: self.has_analytic_path,
            vertex_flags: self.vertex_flags,
            maybe_coverage: self.maybe_coverage,
        }
    }

    fn rewind(&mut self, checkpoint: &PassCheckpoint) {
        self.ranges.truncate(checkpoint.ranges);
        self.seg_start = checkpoint.seg_start;
        self.variant = checkpoint.variant;
        self.color_range = checkpoint.color_range;
        self.has_opaque_interior = checkpoint.has_opaque_interior;
        self.opaque_area = checkpoint.opaque_area;
        self.has_analytic_path = checkpoint.has_analytic_path;
        self.vertex_flags = checkpoint.vertex_flags;
        self.maybe_coverage = checkpoint.maybe_coverage;
    }
}

/// A rollback point for [`Frame::restore`] (used by speculative
/// pass-through layers).
struct FrameSnapshot {
    commands: usize,
    command_sources: usize,
    instances: usize,
    stops: usize,
    passes: usize,
    filters: usize,
    filter_transforms: usize,
    filter_outputs: usize,
    filter_scopes: usize,
    shadows: usize,
    open: Option<OpenPass>,
}

impl Frame {
    /// Active instance count (either compact 32-byte glyphs or full instances).
    #[inline]
    pub const fn instance_len(&self) -> usize {
        if self.compact_glyphs.is_active() {
            self.compact_glyphs.len()
        } else {
            self.instances.len()
        }
    }

    /// Expands any active compact 32-byte glyphs back into full 176-byte
    /// [`Instance`] records when a frame unexpectedly requires a non-compact
    /// feature (second pass, non-glyph draw, clip, blend, or mask).
    #[cold]
    #[inline(never)]
    pub fn materialize_compact_glyphs(&mut self) {
        if !self.compact_glyphs.is_active() {
            return;
        }
        debug_assert!(self.instances.is_empty());
        let len = self.compact_glyphs.len();
        self.instances.reserve(len);
        for g in self.compact_glyphs.as_slice() {
            let ax = f32::from((g.atlas_xy & 0xffff) as u16);
            let ay = f32::from((g.atlas_xy >> 16) as u16);
            let aw = f32::from((g.atlas_wh & 0xffff) as u16);
            let ah = f32::from((g.atlas_wh >> 16) as u16);
            let ox = g.pos[0].floor();
            let oy = g.pos[1].floor();
            let fx = g.pos[0] - ox;
            let fy = g.pos[1] - oy;
            let qw = aw + f32::from(u8::from(fx > 0.0));
            let qh = ah + f32::from(u8::from(fy > 0.0));
            let mut inst = Instance::new(KIND_GLYPH);
            inst.bounds = [ox, oy, ox + qw, oy + qh];
            inst.shape.half = [fx, fy];
            inst.shape.aspect = 1.0;
            inst.color = g.color;
            inst.uv = [ax, ay, 0.0, 0.0];
            inst.params = [0.0, 1.0, 0.0, 0.0];
            inst.meta = [KIND_GLYPH, PAINT_SOLID, 0, 0];
            self.instances.push(inst);
        }
        self.compact_glyphs.detach();
        self.compact_glyph_candidates = 0;
    }

    /// Compacts a pure solid-glyph `instances` list into 32-byte
    /// [`CompactGlyph`] records ahead of Frame 0 upload so text-only scenes
    /// route directly to `glyph_fast` without compiling `engine0` on Frame 0.
    ///
    /// Returns `true` when compacted; returns `false` leaving `instances`
    /// intact if any record cannot be represented losslessly as a
    /// [`CompactGlyph`].
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "exact u16 range and integrality are checked before casting"
    )]
    pub fn compact_instances_to_glyphs(&mut self) -> bool {
        if self.compact_glyphs.is_active() || self.instances.is_empty() {
            return self.compact_glyphs.is_active();
        }
        let slice: &[Instance] = &self.instances;
        let default_params = [0.0f32, 1.0, 0.0, 0.0].map(f32::to_bits);
        for inst in slice {
            if inst.meta != [KIND_GLYPH, PAINT_SOLID, 0, 0]
                || inst.params.map(f32::to_bits) != default_params
                || inst.uv[2] != 0.0
                || inst.uv[3] != 0.0
                || inst.shape.aspect.to_bits() != 1.0_f32.to_bits()
            {
                return false;
            }
            let [fx, fy] = inst.shape.half;
            let x0 = inst.bounds[0];
            let y0 = inst.bounds[1];
            if !(0.0..1.0).contains(&fx)
                || !(0.0..1.0).contains(&fy)
                || x0.floor().to_bits() != x0.to_bits()
                || y0.floor().to_bits() != y0.to_bits()
                || (x0 + fx).floor().to_bits() != x0.to_bits()
                || (y0 + fy).floor().to_bits() != y0.to_bits()
                || ((x0 + fx) - x0).to_bits() != fx.to_bits()
                || ((y0 + fy) - y0).to_bits() != fy.to_bits()
            {
                return false;
            }
            let ax = inst.uv[0];
            let ay = inst.uv[1];
            let aw = (inst.bounds[2] - x0) - f32::from(u8::from(fx > 0.0));
            let ah = (inst.bounds[3] - y0) - f32::from(u8::from(fy > 0.0));
            if !(0.0..=f32::from(u16::MAX)).contains(&ax)
                || !(0.0..=f32::from(u16::MAX)).contains(&ay)
                || !(0.0..=f32::from(u16::MAX)).contains(&aw)
                || !(0.0..=f32::from(u16::MAX)).contains(&ah)
                || f32::from(ax as u16).to_bits() != ax.to_bits()
                || f32::from(ay as u16).to_bits() != ay.to_bits()
                || f32::from(aw as u16).to_bits() != aw.to_bits()
                || f32::from(ah as u16).to_bits() != ah.to_bits()
            {
                return false;
            }
        }
        self.compact_glyphs.activate_vec(slice.len());
        for inst in slice {
            let [fx, fy] = inst.shape.half;
            let x0 = inst.bounds[0];
            let y0 = inst.bounds[1];
            let ax = u32::from(inst.uv[0] as u16);
            let ay = u32::from(inst.uv[1] as u16);
            let aw = u32::from(((inst.bounds[2] - x0) - f32::from(u8::from(fx > 0.0))) as u16);
            let ah = u32::from(((inst.bounds[3] - y0) - f32::from(u8::from(fy > 0.0))) as u16);
            self.compact_glyphs.push(CompactGlyph {
                pos: [x0 + fx, y0 + fy],
                atlas_xy: ax | (ay << 16),
                atlas_wh: aw | (ah << 16),
                color: inst.color,
            });
        }
        self.instances.clear();
        true
    }

    /// Captures the frame's emission state.
    fn snapshot(&self) -> FrameSnapshot {
        FrameSnapshot {
            commands: self.commands.len(),
            command_sources: self.command_sources.len(),
            instances: self.instances.len(),
            stops: self.stops.len(),
            passes: self.passes.len(),
            filters: self.filters.len(),
            filter_transforms: self.filter_transforms.len(),
            filter_outputs: self.filter_outputs.len(),
            filter_scopes: self.filter_scopes.len(),
            shadows: self.shadows.len(),
            open: self.open.clone(),
        }
    }

    /// Reverts every emission since `snap`.
    fn restore(&mut self, snap: FrameSnapshot) {
        self.commands.truncate(snap.commands);
        self.command_sources.truncate(snap.command_sources);
        self.instances.truncate(snap.instances);
        self.stops.truncate(snap.stops);
        self.passes.truncate(snap.passes);
        self.reduces.retain(|&(pass, _)| pass < snap.passes);
        self.filters.truncate(snap.filters);
        self.filter_transforms.truncate(snap.filter_transforms);
        self.filter_outputs.truncate(snap.filter_outputs);
        self.filter_scopes.truncate(snap.filter_scopes);
        self.shadows.truncate(snap.shadows);
        self.open = snap.open;
        // Entries recorded since the snapshot index reverting instances;
        // the ones kept precede it and belong to the restored open pass.
        let keep = self
            .tier_scratch
            .iter()
            .position(|entry| entry.src_index as usize >= snap.instances)
            .unwrap_or(self.tier_scratch.len());
        self.tier_scratch.truncate(keep);
    }

    /// Removes pass `i` and shifts the pass indexes recorded in `shadows`
    /// and `filters` down past it.
    fn remove_pass(&mut self, i: usize) {
        fn shift<T>(indexed: &mut Vec<(usize, T)>, removed: usize) {
            indexed.retain_mut(|(pass, _)| {
                if *pass == removed {
                    return false;
                }
                if *pass > removed {
                    *pass -= 1;
                }
                true
            });
        }
        self.passes.remove(i);
        shift(&mut self.shadows, i);
        shift(&mut self.filters, i);
        shift(&mut self.filter_transforms, i);
        shift(&mut self.filter_outputs, i);
        shift(&mut self.mips, i);
        shift(&mut self.reduces, i);
        self.filter_scopes.retain_mut(|scope| {
            if scope.filter_pass == Some(i) || scope.composite_pass == i {
                return false;
            }
            if scope.passes_start > i {
                scope.passes_start -= 1;
            }
            if scope.last_pass >= i {
                scope.last_pass = scope.last_pass.saturating_sub(1);
            }
            if let Some(pass) = &mut scope.filter_pass
                && *pass > i
            {
                *pass -= 1;
            }
            if scope.composite_pass > i {
                scope.composite_pass -= 1;
            }
            true
        });
    }

    /// This frame's pyramid reduce count: one globals slot per level
    /// step of every levelled capture pass.
    pub fn reduce_slots(&self) -> u32 {
        self.reduces.iter().map(|&(_, levels)| levels - 1).sum()
    }
}

impl Frame {
    /// Reuses this frame's allocations for the next lowering.
    pub fn reset(&mut self) {
        self.revision += 1;
        self.commands.clear();
        self.command_sources.clear();
        self.instances.clear();
        self.compact_glyphs.clear();
        self.compact_glyph_candidates = 0;
        self.stops.clear();
        for mut pass in self.passes.drain(..) {
            pass.ranges.clear();
            if pass.ranges.capacity() > 0 && self.ranges_pool.len() < 16 {
                self.ranges_pool.push(pass.ranges);
            }
        }
        self.content.clear();
        self.external.clear();
        self.filters.clear();
        self.filter_transforms.clear();
        self.filter_outputs.clear();
        self.filter_scopes.clear();
        self.shadows.clear();
        self.mips.clear();
        self.reduces.clear();
        self.tier_scratch.clear();
        self.open = None;
    }

    /// Declared output dimensions `(width, height)` for filtered pass
    /// `pass_index`, if different from or resolved alongside `filters`.
    #[must_use]
    pub fn filter_output_size(&self, pass_index: usize) -> Option<(u32, u32)> {
        self.filter_outputs
            .iter()
            .find(|&&(index, _)| index == pass_index)
            .map(|&(_, size)| size)
    }

    /// Returns the layer-local-to-target transform for `pass_index` if its
    /// filter runs in [`cherenkov::FilterSpace::Local`].
    #[must_use]
    pub fn filter_transform(&self, pass_index: usize) -> Option<Affine> {
        self.filter_transforms
            .iter()
            .find(|&&(index, _)| index == pass_index)
            .map(|&(_, transform)| transform)
    }

    /// Resolves declared output dimensions for every filtered layer scope
    /// (and enclosing scratch scope) in post-order, updating scratch pass
    /// capture regions and downstream composite placement/quads without
    /// re-lowering.
    pub fn resolve_filter_outputs(&mut self, filters: &Registry) -> Result<(), RenderError> {
        self.filter_outputs.clear();
        if self.filter_scopes.is_empty() {
            return Ok(());
        }
        for scope in self.filter_scopes.iter().rev() {
            if scope.needs_backdrop_copy {
                self.passes[scope.composite_pass].backdrop_copy = scope.prior_backdrop_copy;
            }
        }
        for index in 0..self.filter_scopes.len() {
            let scope = self.filter_scopes[index];
            if scope.extent.0 == 0 || scope.extent.1 == 0 {
                continue;
            }
            let tight = self.scope_tight_region(&scope);
            let (input_region, output_size) = resolve_scope_extent(&scope, filters, tight)?;

            for pass in &mut self.passes[scope.passes_start..=scope.last_pass] {
                if pass.target == scope.target {
                    pass.region = input_region;
                }
            }
            if let Some(filter_pass) = scope.filter_pass {
                self.filter_outputs.push((filter_pass, output_size));
            }
            let quad_region = self.update_scope_composite(&scope, input_region, output_size);
            if scope.needs_backdrop_copy {
                let pass = &mut self.passes[scope.composite_pass];
                pass.backdrop_copy = Some(pass.backdrop_copy.map_or(quad_region, |prev| {
                    let x0 = prev[0].min(quad_region[0]);
                    let y0 = prev[1].min(quad_region[1]);
                    let x1 = (prev[0] + prev[2]).max(quad_region[0] + quad_region[2]);
                    let y1 = (prev[1] + prev[3]).max(quad_region[1] + quad_region[3]);
                    [x0, y0, x1 - x0, y1 - y0]
                }));
            }
        }
        Ok(())
    }

    fn scope_tight_region(&self, scope: &FilterScope) -> [u32; 4] {
        if !matches!(scope.bounds, FilterScopeBounds::Tight) {
            return [0; 4];
        }
        let mut min = [f32::INFINITY; 2];
        let mut max = [f32::NEG_INFINITY; 2];
        for pass in &self.passes[scope.passes_start..=scope.last_pass] {
            if pass.target != scope.target {
                continue;
            }
            for range in &pass.ranges {
                let start = range.instances.start as usize;
                let end = range.instances.end as usize;
                for inst in &self.instances[start..end] {
                    let b = device_bbox(inst);
                    if b.iter().any(|v| !v.is_finite()) {
                        continue;
                    }
                    min[0] = min[0].min(b[0]);
                    min[1] = min[1].min(b[1]);
                    max[0] = max[0].max(b[2]);
                    max[1] = max[1].max(b[3]);
                }
            }
        }
        padded_region(min, max, scope.extent.0, scope.extent.1)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "region and output dimensions fit surface-sized coordinates"
    )]
    fn update_scope_composite(
        &mut self,
        scope: &FilterScope,
        input_region: [u32; 4],
        output_size: (u32, u32),
    ) -> [u32; 4] {
        let extent = scope.extent;
        let (placed_origin, quad_region) = if output_size == (input_region[2], input_region[3]) {
            ([input_region[0], input_region[1]], input_region)
        } else {
            let ox = input_region[0].min(extent.0.saturating_sub(output_size.0));
            let oy = input_region[1].min(extent.1.saturating_sub(output_size.1));
            let cw = output_size.0.min(extent.0.saturating_sub(ox));
            let ch = output_size.1.min(extent.1.saturating_sub(oy));
            ([ox, oy], [ox, oy, cw, ch])
        };

        let inst = &mut self.instances[scope.composite_inst];
        let grad_stop = inst.grad_stop() as usize;
        match scope.composite {
            FilterScopeComposite::ContentEffect => {
                let stop = &mut self.stops[grad_stop];
                stop.color[0] = placed_origin[0] as f32;
                stop.color[1] = placed_origin[1] as f32;
                stop.offset = output_size.0 as f32;
                stop.pad[0] = output_size.1 as f32;
            }
            FilterScopeComposite::Texture => {
                inst.bounds = [
                    quad_region[0] as f32,
                    quad_region[1] as f32,
                    (quad_region[0] + quad_region[2]) as f32,
                    (quad_region[1] + quad_region[3]) as f32,
                ];
                let stop = &mut self.stops[grad_stop];
                stop.color[0] = placed_origin[0] as f32;
                stop.color[1] = placed_origin[1] as f32;
            }
        }
        quad_region
    }
}

fn resolve_scope_extent(
    scope: &FilterScope,
    filters: &Registry,
    tight: [u32; 4],
) -> Result<([u32; 4], (u32, u32)), RenderError> {
    let extent = scope.extent;
    let full_region = [0, 0, extent.0, extent.1];
    let tight_nonempty = tight[2] > 0 && tight[3] > 0;
    let Some(key) = scope.filter else {
        return Ok(match scope.bounds {
            FilterScopeBounds::Destructive(clip) => (clip, (clip[2], clip[3])),
            FilterScopeBounds::Tight if tight_nonempty => (tight, (tight[2], tight[3])),
            FilterScopeBounds::FullSurface | FilterScopeBounds::Tight => (full_region, extent),
        });
    };
    match scope.bounds {
        FilterScopeBounds::FullSurface => Ok((full_region, filters.output_size(key, extent)?)),
        FilterScopeBounds::Destructive(clip) => {
            let input = if clip[2] > 0 && clip[3] > 0 {
                clip
            } else {
                full_region
            };
            let out = filters.output_size(key, (input[2], input[3]))?;
            Ok((input, out))
        }
        FilterScopeBounds::Tight if filters.preserves_surface_input(key) || !tight_nonempty => {
            Ok((full_region, filters.output_size(key, extent)?))
        }
        FilterScopeBounds::Tight => {
            let tight_size = (tight[2], tight[3]);
            let declared_tight = filters.output_size(key, tight_size)?;
            let declared_full = filters.output_size(key, extent)?;
            if declared_tight == tight_size && declared_full == extent {
                Ok((full_region, declared_full))
            } else {
                Ok((tight, declared_tight))
            }
        }
    }
}

/// How an isolation scope bounds its captured scratch region.
#[derive(Clone, Copy, Debug)]
pub enum FilterScopeBounds {
    /// Full surface required (e.g. an interior backdrop capture).
    FullSurface,
    /// Destructive blend bounded by its effective clip region.
    Destructive([u32; 4]),
    /// Bounded tightly to the drawn instances inside the scratch.
    Tight,
}

/// How a filter scope composites back into its enclosing pass.
#[derive(Clone, Copy, Debug)]
pub enum FilterScopeComposite {
    /// Standard `PAINT_TEXTURE` composite quad.
    Texture,
    /// Content-effect composite (`PAINT_BACKDROP` / `EFFECT_CONTENT`).
    ContentEffect,
}

/// A lowered scratch isolation carrying or enclosing a layer filter, recorded
/// in post-order so output-size propagation resolves nested and reactive
/// scopes without re-lowering.
#[derive(Clone, Copy, Debug)]
pub struct FilterScope {
    /// The scratch target holding the scope's captured subtree.
    pub target: Target,
    /// First pass index in `frame.passes` owned by this isolation.
    pub passes_start: usize,
    /// Last pass index in `frame.passes` owned by this isolation.
    pub last_pass: usize,
    /// Pass running `FilterKey::Layer`, if this scope itself is filtered.
    pub filter_pass: Option<usize>,
    /// Registered layer filter key, if this scope itself is filtered.
    pub filter: Option<FilterKey>,
    /// Enclosing pass into which this scope's composite instance draws.
    pub composite_pass: usize,
    /// Instance index of this scope's composite draw in `frame.instances`.
    pub composite_inst: usize,
    /// How this scope's input scratch capture is bounded.
    pub bounds: FilterScopeBounds,
    /// Composite path targeting `composite_inst`.
    pub composite: FilterScopeComposite,
    /// Whether this composite required a backdrop copy on `composite_pass`.
    pub needs_backdrop_copy: bool,
    /// Any `backdrop_copy` already present on `composite_pass` from non-filter
    /// draws before the first filter scope targeted it.
    pub prior_backdrop_copy: Option<[u32; 4]>,
    /// Coordinate extent `(width, height)` in which this scope was lowered
    /// (the surface size at top level, or the padded silhouette size inside a
    /// shadow capture).
    pub extent: (u32, u32),
}

/// A clip shape with its device-to-clip-local transform, plus its device
/// rectangle when it is axis-aligned.
#[derive(Clone, Copy, Debug)]
struct DeviceClip {
    /// Device to clip-local.
    inv: Affine,
    /// The centred clip shape.
    shape: Shape,
    /// The clip's device-space rectangle, when it is one.
    aligned_rect: Option<Rect>,
    /// A rasterized path-coverage mask.
    mask: Option<ClipMask>,
}

/// A path-clip mask: stored in the atlas or on its own texture, or
/// produced by a pending raster the render thread will store — then
/// `uv.zw` of every instance emitted under it is patched by
/// `Lowering::mask_patches`.
#[derive(Clone, Copy, Debug)]
enum ClipMask {
    /// Stored in the atlas: the atlas origin is `cell.atlas`.
    Cell(MaskCell),
    /// Stored on a dedicated texture: the mask's content-hash key,
    /// bound at group-1 binding 3.
    Texture(MaskCell, u64),
    /// Pending its raster (index into `Lowering::pending`).
    Pending(MaskCell, u32),
}

impl ClipMask {
    /// The mask data: device rect, size, and the pending-or-stored atlas
    /// origin.
    const fn cell(self) -> MaskCell {
        match self {
            Self::Cell(m) | Self::Texture(m, _) | Self::Pending(m, _) => m,
        }
    }

    /// This mask shifted by `(dx, dy)` device pixels.
    fn translated(self, dx: f64, dy: f64) -> Self {
        match self {
            Self::Cell(m) => Self::Cell(m.translated(dx, dy)),
            Self::Texture(m, key) => Self::Texture(m.translated(dx, dy), key),
            Self::Pending(m, i) => Self::Pending(m.translated(dx, dy), i),
        }
    }
}

/// f64 to f32; instance data is f32 by design.
#[expect(clippy::cast_possible_truncation)]
const fn f32_f64(v: f64) -> f32 {
    v as f32
}

/// `count` stays a valid coverage-order index: `shader.wgsl` derives each
/// instance's depth as `bitcast<f32>(0x3e000000u + ii * 8u)`, injective only
/// below `MAX_PASS_INSTANCES`. A scene that draws more into one pass is a
/// contract violation; the instances past the bound alias the depths of
/// earlier ones and may composite out of order.
fn check_instance_bound(count: usize) {
    if count > MAX_PASS_INSTANCES {
        contract_violation!(
            "a coverage-order pass emits at most MAX_PASS_INSTANCES ({MAX_PASS_INSTANCES}) instances, found {count}; instances past the bound share depths with earlier ones and may composite out of order"
        );
    }
}

#[expect(clippy::cast_possible_truncation, reason = "bounded above")]
fn instance_index(count: usize) -> u32 {
    check_instance_bound(count);
    count as u32
}

/// Encodes a premultiplied linear clear colour into `SrgbEncoded` out of line
/// so the common `Linear` path in [`Lowering::run`] keeps its hot code shape.
#[cold]
#[inline(never)]
fn encode_clear_srgb(clear: [f32; 4]) -> [f32; 4] {
    let mut out = [clear];
    filtrate_core::space::to_srgb(&mut out);
    out[0]
}

fn aa_margin(transform: Affine) -> f64 {
    let [c0, c1, c2, c3, _, _] = transform.as_coeffs();
    let lmin = c0.hypot(c1).min(c2.hypot(c3));
    if lmin <= 1e-9 { 0.0 } else { 2.0 / lmin }
}

/// The opaque-interior tier `inst` earns: nonzero when it is a fully
/// opaque solid fill of a whole ellipse (exponent 2, corner radii all
/// `half.x`) large enough on screen that a wider inscribed polygon pays
/// — 1 for 16 sides at [`ELLIPSE_TIER16_MIN_AREA`], 2 for 32 at
/// [`ELLIPSE_TIER32_MIN_AREA`] — else 0 for the inscribed octagon.
#[expect(
    clippy::float_cmp,
    reason = "exact gates mirroring the shader's alpha and ellipse tests"
)]
#[expect(
    clippy::inline_always,
    reason = "one early-out chain on the per-instance push path; the kind and paint tests must fold into the caller"
)]
#[inline(always)]
fn interior_tier(inst: &Instance) -> u32 {
    let s = &inst.shape;
    // The ellipse is inside its device bounds: under the lowest tier
    // threshold the projected ellipse area (pi/4 of it at most) cannot
    // qualify — a cheap first filter. A degenerate bound fails it too.
    if inst.meta[0] != KIND_FILL
        || inst.meta[1] != PAINT_SOLID
        || s.exponent != 2.0
        || f64::from(inst.bounds[2] - inst.bounds[0]) * f64::from(inst.bounds[3] - inst.bounds[1])
            < ELLIPSE_TIER16_MIN_AREA
        || s.radii != [s.half[0]; 4]
        || inst.color[3] * inst.params[1] != 1.0
    {
        return 0;
    }
    let det =
        f64::from(inst.affine[0].mul_add(inst.affine[3], -(inst.affine[1] * inst.affine[2]))).abs();
    let area = std::f64::consts::PI
        * f64::from(s.half[0])
        * f64::from(s.half[0])
        * f64::from(s.aspect)
        * det;
    u32::from(area >= ELLIPSE_TIER16_MIN_AREA) + u32::from(area >= ELLIPSE_TIER32_MIN_AREA)
}

/// Maximum stop count handled by the original linear-search module.
const GRADIENT_LINEAR_STOPS: u32 = 8;

/// The specialised fragment pipeline `inst` requires: the union variant
/// for a backdrop member drawing against the group's shared field, the
/// long-gradient module for a gradient past `GRADIENT_LINEAR_STOPS`, the
/// image variant for an image paint sampling source-encoded texels, the
/// uber-shader when it reads rare fields (clip, mask, inner, strokes,
/// other non-solid paint), the shadow kernel otherwise for shadows, and
/// the trivial coverage path for solid fills, spans, and glyphs.
#[inline]
#[expect(
    clippy::float_cmp,
    reason = "zero radii identify sharp geometry; a nonzero corner needs the general shader"
)]
fn variant_of(inst: &Instance, stops: &[Stop]) -> ShaderVariant {
    let flags = inst.meta[3] >> 24;
    if (flags & FLAG_UNION) != 0 {
        return ShaderVariant::Union;
    }
    if is_gradient(inst) && inst.meta[3] & 0xffff > GRADIENT_LINEAR_STOPS {
        return ShaderVariant::LongGradient;
    }
    if is_gradient(inst)
        && (flags & (FLAG_HAS_CLIP | FLAG_HAS_MASK | FLAG_HAS_INNER)) == 0
        && matches!(inst.meta[0], KIND_FILL | KIND_SPAN)
    {
        return ShaderVariant::Gradient;
    }
    if (flags & (FLAG_HAS_CLIP | FLAG_HAS_MASK | FLAG_HAS_INNER)) != 0
        || inst.meta[1] != PAINT_SOLID
        || matches!(inst.meta[0], KIND_STROKE_OFFSET | KIND_STROKE_DIST)
    {
        // An image paint is never solid, so every image instance reaches
        // this branch; testing it here keeps the solid path free of it.
        // `SOURCE` first: in that order the common path compiles to the
        // same instructions as without the image variant.
        if (inst.meta[3] & super::image_storage::SOURCE) != 0 && inst.meta[1] == PAINT_IMAGE {
            return ShaderVariant::Image;
        }
        let sharp_clip = || {
            crate::render::instance::read_clip_stops(stops, inst.clip_stop())
                .1
                .radii
                == [0.0; 4]
        };
        if inst.meta[0] == KIND_FILL
            && inst.meta[1] == PAINT_SOLID
            && flags == FLAG_HAS_CLIP
            && inst.shape.radii == [0.0; 4]
            && sharp_clip()
        {
            return ShaderVariant::Glyph;
        }
        if matches!(inst.meta[0], KIND_GLYPH | KIND_SPAN)
            && inst.meta[1] == PAINT_SOLID
            && ((flags & FLAG_HAS_CLIP) == 0 || sharp_clip())
        {
            return ShaderVariant::Glyph;
        }
        if inst.meta[0] == KIND_SPAN
            && inst.meta[1] == PAINT_TEXTURE
            && (inst.meta[3] & !((FLAG_TEX_SRGB | FLAG_BLEND_SRC | FLAG_HAS_CLIP) << 24)) == 0
        {
            if flags & FLAG_HAS_CLIP == 0 {
                return ShaderVariant::Composite;
            }
            if sharp_clip() {
                return ShaderVariant::ClippedComposite;
            }
        }
        return ShaderVariant::Full;
    }
    if inst.meta[0] == KIND_SHADOW && inst.params[0] > 0.0 {
        return ShaderVariant::Shadow;
    }
    ShaderVariant::Simple
}

/// Whether `inst` paints a linear, radial or sweep gradient.
const fn is_gradient(inst: &Instance) -> bool {
    matches!(
        inst.meta[1] & 0xffff,
        PAINT_LINEAR | PAINT_RADIAL | PAINT_SWEEP
    )
}

/// The variant `inst` draws with when the open range draws with `open`:
/// a gradient the uber-shader would draw joins an open long-gradient
/// range instead. That module evaluates every linear, radial and sweep
/// paint the uber-shader does, and its upper-bound search selects the
/// same stop interval as the linear scan, so interleaved short and long
/// gradients share one draw instead of switching pipelines per instance.
#[inline]
fn variant_after(open: ShaderVariant, inst: &Instance, stops: &[Stop]) -> ShaderVariant {
    let variant = variant_of(inst, stops);
    if matches!(open, ShaderVariant::LongGradient)
        && matches!(variant, ShaderVariant::Full | ShaderVariant::Gradient)
        && is_gradient(inst)
    {
        return ShaderVariant::LongGradient;
    }
    variant
}

/// One shaped instance's geometry, whatever its paint resolves from.
#[derive(Clone, Copy)]
struct ShapedGeometry {
    /// `KIND_*`.
    kind: u32,
    /// Content -> instance-local, including the box's centring.
    local: Affine,
    /// Content transform without the centring (for the AA margin).
    ambient: Affine,
    /// The centred shape.
    shape: super::instance::Shape,
    /// The inner shape of an offset stroke.
    inner: Option<super::instance::Shape>,
    /// Uninflated local bounds.
    bounds: Rect,
    /// The margin that is not antialiasing.
    extra_margin: f64,
    /// `params[0]`.
    param_x: f32,
    /// `meta[3]` flag bits.
    flags: u32,
}

/// The part of a shadow its following opaque fill hides, in shadow-local
/// space: the fill's rounded box minus its corner squares, as the union of
/// `wide` (corner rows excluded) and `tall` (corner columns excluded).
/// Both are inset by an antialiasing margin so the fill's edge pixels stay.
#[derive(Clone, Copy, PartialEq)]
struct Cover {
    wide: Rect,
    tall: Rect,
}

/// The four border strips of `b` minus the covered box `c`: top and
/// bottom run the full width, left and right fit between them. Strips
/// may be empty; `c` need not lie inside `b`.
const fn border_strips(b: Rect, c: Rect) -> [Rect; 4] {
    [
        Rect::new(b.x0, b.y0, b.x1, c.y0),
        Rect::new(b.x0, c.y1, b.x1, b.y1),
        Rect::new(b.x0, c.y0, c.x0, c.y1),
        Rect::new(c.x1, c.y0, b.x1, c.y1),
    ]
}

/// The up-to-eight strips of `b` minus the cover `c`: full-width top and
/// bottom strips above/below `wide`, the four corner blocks beside `wide`
/// but above/below `tall`, and the two side strips beside `tall`. A cover
/// box that misses `b` degenerates to the four [`border_strips`] of the
/// other; empty strips are dropped.
fn cover_strips(b: Rect, c: Cover) -> impl Iterator<Item = Rect> {
    let nonempty = |r: Rect| r.width() > 0.0 && r.height() > 0.0;
    let w = c.wide.intersect(b);
    let t = c.tall.intersect(b);
    // The strip layout below needs `w` to span the rows `t` does not;
    // swap when `t` reaches higher or lower than `w`.
    let (w, t) = if t.y0 < w.y0 || t.y1 > w.y1 {
        (t, w)
    } else {
        (w, t)
    };
    let mut rects = [Rect::ZERO; 8];
    match (nonempty(w), nonempty(t)) {
        (true, true) => {
            rects = [
                Rect::new(b.x0, b.y0, b.x1, w.y0),
                Rect::new(b.x0, w.y1, b.x1, b.y1),
                Rect::new(b.x0, w.y0, w.x0, t.y0),
                Rect::new(w.x1, w.y0, b.x1, t.y0),
                Rect::new(b.x0, t.y1, w.x0, w.y1),
                Rect::new(w.x1, t.y1, b.x1, w.y1),
                Rect::new(b.x0, t.y0, t.x0, t.y1),
                Rect::new(t.x1, t.y0, b.x1, t.y1),
            ];
        }
        (true, false) => rects[..4].copy_from_slice(&border_strips(b, w)),
        (false, true) => rects[..4].copy_from_slice(&border_strips(b, t)),
        (false, false) => rects[0] = b,
    }
    rects.into_iter().filter(move |r| nonempty(*r))
}

/// A layer's retained content and device output.
pub struct ContentData {
    pub(crate) retained: cherenkov::lowering::Content<Op, Emission>,
    /// When a layer is replaced every frame (`replace_streak >= 2`), holds the
    /// incoming picture directly for single-pass streaming lowering, skipping
    /// `retained`'s `Vec<Op>` and `Vec<Realization<Emission>>` rebuild.
    stream: Option<cherenkov::Picture>,
    stream_rejected: bool,
    /// `fonts_gen` at which `stream` last passed `can_stream_directly`.
    stream_verified: Option<u64>,
    pub(crate) storage: EmissionStorage,
    pub(crate) range: Option<super::present::ColorRange>,
    replace_streak: u8,
    replaced_this_frame: bool,
    transform_streak: u8,
    last_transform: Option<Affine>,
    /// Last `(revision, transform)` emitted through streaming or compact-glyph
    /// lowering without content replacement, so partial damage retains matching
    /// command signatures on unchanged frames.
    stream_revision: Option<(u64, Affine)>,
}

impl ContentData {
    pub fn new(list: cherenkov::Picture) -> Self {
        Self {
            retained: cherenkov::lowering::Content::new(list),
            stream: None,
            stream_rejected: false,
            stream_verified: None,
            storage: EmissionStorage::default(),
            range: None,
            replace_streak: 0,
            replaced_this_frame: true,
            transform_streak: 0,
            last_transform: None,
            stream_revision: None,
        }
    }

    pub(crate) const fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    pub(crate) fn stream_display_list(&self) -> Option<&cherenkov::DisplayList> {
        self.stream.as_ref().map(cherenkov::Picture::display_list)
    }

    pub(crate) fn flush_stream(&mut self) {
        self.stream_verified = None;
        self.stream_revision = None;
        if let Some(pic) = self.stream.take() {
            let _ = self.retained.replace(pic);
        }
    }

    pub fn replace(&mut self, list: cherenkov::Picture) -> cherenkov::Picture {
        if let Some(prev) = self.stream.as_ref() {
            let changed = *prev != list;
            let previous = self.stream.replace(list).expect("checked above");
            if changed {
                self.stream_verified = None;
                self.stream_revision = None;
                self.replaced_this_frame = true;
                self.reset_storage();
            }
            return previous;
        }
        if !self.stream_rejected && self.replace_streak >= 2 {
            let empty = cherenkov::Picture::record(|_| {});
            let (previous, _) = self.retained.replace(empty);
            self.retained.invalidate();
            let changed = previous != list;
            self.stream = Some(list);
            self.stream_verified = None;
            if changed {
                self.stream_revision = None;
                self.replaced_this_frame = true;
                self.reset_storage();
            }
            return previous;
        }
        let (previous, changed) = self.retained.replace(list);
        if changed {
            self.stream_revision = None;
            self.replaced_this_frame = true;
            self.reset_storage();
        }
        previous
    }

    /// Applies a structural edit: the content is lowered again, so its
    /// emitted storage goes as after a replacement.
    pub fn edit(&mut self, edit: cherenkov::Edit) {
        self.flush_stream();
        self.retained.edit(edit);
        self.stream_revision = None;
        self.reset_storage();
    }

    /// Drops the device storage emitted for the previous lowering.
    fn reset_storage(&mut self) {
        self.range = None;
        self.storage.instances.clear();
        self.storage.full_instances.clear();
        self.storage.stops.clear();
        self.storage.templates.clear();
        self.storage.covers.clear();
        // The emissions these ranges served are gone with the picture —
        // clear them too or orphaned entries outlive every compaction
        // check (#119).
        self.storage.refs.clear();
        self.storage.geometry.flag_reconcile();
    }

    pub fn gpu_input_bytes(&self, shared: &mut crate::render::projective::Memory) -> u64 {
        (self.storage.templates.capacity() * size_of::<InstanceTemplate>()
            + self.storage.covers.capacity() * size_of::<Cover>()
            + self.storage.instances.capacity() * size_of::<RetainedInstance>()
            + self.storage.full_instances.capacity() * size_of::<RetainedConvex>()
            + self.storage.stops.capacity() * size_of::<Stop>()
            + self.storage.refs.capacity() * size_of::<(u32, u64)>()
            + self.storage.stream_polylines.capacity() * size_of::<CachedStreamPolyline>()
            + self
                .storage
                .stream_polylines
                .iter()
                .map(CachedStreamPolyline::heap_bytes)
                .sum::<usize>()
            + self.storage.gpu_paths.capacity() * std::mem::size_of::<(usize, PreparedGpu)>()
            + self.storage.picture_domains.capacity()
                * std::mem::size_of::<(usize, picture::PreparedDomain)>()
            + self
                .storage
                .gpu_paths
                .values()
                .map(|entry| entry.path.heap_bytes())
                .sum::<usize>()) as u64
            + self.storage.geometry.heap_bytes()
            + self
                .storage
                .picture_domains
                .values()
                .map(|domain| domain.source_bytes(shared))
                .sum::<u64>()
    }

    pub fn into_picture(mut self) -> cherenkov::Picture {
        self.stream
            .take()
            .unwrap_or_else(|| self.retained.into_picture())
    }

    pub fn picture(list: cherenkov::Picture) -> Self {
        Self {
            retained: cherenkov::lowering::Content::picture(list),
            stream: None,
            stream_rejected: false,
            stream_verified: None,
            storage: EmissionStorage::default(),
            range: None,
            replace_streak: 0,
            replaced_this_frame: false,
            transform_streak: 0,
            last_transform: None,
            stream_revision: None,
        }
    }

    pub fn update(&mut self, updates: Vec<cherenkov::SlotUpdate>) {
        self.flush_stream();
        if !updates.is_empty() {
            // A patch can retire realizations — and their geometry
            // digests — without `ops` reporting a changed leaf.
            self.storage.geometry.flag_reconcile();
            self.stream_revision = None;
        }
        self.retained.update(updates);
        self.range = None;
    }

    pub fn invalidate(&mut self) {
        self.flush_stream();
        self.retained.invalidate();
        self.stream_revision = None;
        self.range = None;
        self.storage = EmissionStorage::default();
    }

    /// Rebuild emissions after picture admission changes their raster target.
    /// Compiled operations and prepared geometry do not depend on that target.
    pub fn discard_emissions(&mut self) {
        self.retained.trim();
        self.stream_revision = None;
        self.storage = EmissionStorage {
            gpu_paths: std::mem::take(&mut self.storage.gpu_paths),
            picture_domains: std::mem::take(&mut self.storage.picture_domains),
            geometry: std::mem::take(&mut self.storage.geometry),
            ..EmissionStorage::default()
        };
    }

    /// Whether the content samples `resource`.
    pub fn references(
        &self,
        resource: cherenkov::ResourceId,
        text: &cherenkov::TextLayouts,
    ) -> bool {
        if let Some(pic) = &self.stream {
            return text.samples(pic.display_list(), resource);
        }
        self.retained.references(resource, text)
    }

    /// Discards the lowering of content that samples image `id`, whose
    /// dimensions changed behind the same id.
    pub fn invalidate_image(&mut self, id: cherenkov::ImageId) {
        if self.stream.as_ref().is_some_and(|pic| {
            pic.display_list()
                .references(cherenkov::ResourceId::Image(id))
        }) {
            self.flush_stream();
        }
        if self.retained.invalidate_image(id) {
            self.stream_revision = None;
            self.range = None;
            self.storage = EmissionStorage::default();
        }
    }

    pub fn trim(&mut self) {
        self.retained.trim();
        self.stream_revision = None;
        self.range = None;
        self.storage = EmissionStorage::default();
    }
}

/// A layer's device data. Leaf ranges remain independent for dirty updates.
#[derive(Default)]
pub struct EmissionStorage {
    gpu_paths: FxHashMap<usize, PreparedGpu>,
    picture_domains: FxHashMap<usize, picture::PreparedDomain>,
    /// CPU-route path geometry retained across content replacements by
    /// semantic key; bounded to the latest walk's marks.
    pub(crate) geometry: GeometryCache,
    templates: Vec<InstanceTemplate>,
    covers: Vec<Cover>,
    pub(crate) instances: Vec<RetainedInstance>,
    /// Per-piece geometry for multi-piece analytic leaves whose pieces carry
    /// distinct per-instance vertices (`KIND_CONVEX` stroke decomposition),
    /// sharing one [`InstanceTemplate`] per leaf.
    full_instances: Vec<RetainedConvex>,
    stops: Vec<Stop>,
    /// `(shelf slot, band epoch)` atlas references every retained
    /// emission samples, addressed by `Emission::refs` ranges.
    pub(crate) refs: Vec<(u32, u64)>,
    /// Similarity-invariant local-space `KIND_CONVEX` decompositions for
    /// streaming stroked polylines (`>= 32` elements), retained across
    /// per-frame `ContentData::replace` calls while the polyline stays live.
    stream_polylines: Vec<CachedStreamPolyline>,
}

const STREAM_POLYLINE_CACHE_MIN_ELEMENTS: usize = 32;
const MAX_CACHED_STREAM_POLYLINES: usize = 4;

const CACHED_ORIENTED_QUAD: u8 = 0;
const CACHED_BBOX_QUAD: u8 = 1;
const CACHED_BBOX_TRI: u8 = 2;
const CACHED_BBOX_PENT: u8 = 3;
const CACHED_ROUND_CAP: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct StreamPolylineKey {
    len: usize,
    width_bits: u64,
    miter_limit_bits: u64,
    start_cap: u8,
    end_cap: u8,
    quick_hash: u64,
}

#[derive(Clone, Copy)]
struct CachedPolylinePiece {
    /// Pre-scaled vertices `[v0x, v0y, v1x, v1y, v2x, v2y, v3x, v3y]` at
    /// `(built_sx, built_sy)` (for `CACHED_ROUND_CAP`: `[cx, cy, p0x, p0y, p1x, p1y, 0, 0]`).
    v: [f32; 8],
    /// Pre-scaled padded oriented bounds `[u_lo*sf - 1.5, v_lo*sf - 1.5, u_hi*sf + 1.5, v_hi*sf + 1.5]`
    /// for `CACHED_ORIENTED_QUAD`, or pre-scaled padded bbox `[x0 - 1.5, y0 - 1.5, x1 + 1.5, y1 + 1.5]`
    /// for `CACHED_BBOX_QUAD` / `CACHED_BBOX_TRI`.
    ob: [f32; 4],
    flags: u16,
    kind: u8,
    has_extra: u8,
    extra: u32,
}

struct CachedStreamPolyline {
    key: StreamPolylineKey,
    source: std::sync::Weak<[PathEl]>,
    points: Vec<[f64; 2]>,
    local_bounds: [f32; 4],
    hw_local: f32,
    built_sx: f32,
    built_sy: f32,
    built_sf: f32,
    pieces: Vec<CachedPolylinePiece>,
    extras: Vec<[f32; 4]>,
    used: bool,
}

impl CachedStreamPolyline {
    const fn heap_bytes(&self) -> usize {
        self.points.capacity() * size_of::<[f64; 2]>()
            + self.pieces.capacity() * size_of::<CachedPolylinePiece>()
            + self.extras.capacity() * size_of::<[f32; 4]>()
    }
}

/// L0 cache for glyph runs in `stream_commands` sharing a font, size, empty
/// variation coordinates, and transform. Holds up to 8 active `(font, size)`
/// entries on the stack so multi-script documents (Latin/CJK/Arabic/Indic/Thai)
/// avoid per-run `fonts.get`, `canonical_glyph_scale`, and `atlas.strike`
/// lookups when runs alternate between scripts.
#[derive(Clone, Copy)]
struct StreamGlyphCache<'a> {
    font_raw: u64,
    size_bits: u32,
    font: &'a FontData,
    base_key: glyph::GlyphKey,
    strike: Option<&'a glyph::StrikeCache>,
    bilinear: bool,
    quad_scale: f64,
}

struct StreamGlyphCacheTable<'a> {
    entries: [std::mem::MaybeUninit<StreamGlyphCache<'a>>; 8],
    len: usize,
    next_evict: usize,
}

impl<'a> StreamGlyphCacheTable<'a> {
    const fn new() -> Self {
        Self {
            entries: [const { std::mem::MaybeUninit::uninit() }; 8],
            len: 0,
            next_evict: 0,
        }
    }

    #[inline]
    const fn clear(&mut self) {
        self.len = 0;
        self.next_evict = 0;
    }

    #[inline]
    fn get(&self, font_raw: u64, size_bits: u32) -> Option<StreamGlyphCache<'a>> {
        for slot in &self.entries[..self.len] {
            // SAFETY: `entries[..self.len]` are initialized by `insert`.
            let c = unsafe { slot.assume_init() };
            if c.font_raw == font_raw && c.size_bits == size_bits {
                return Some(c);
            }
        }
        None
    }

    #[inline]
    const fn insert(&mut self, entry: StreamGlyphCache<'a>) {
        if self.len < self.entries.len() {
            self.entries[self.len].write(entry);
            self.len += 1;
        } else {
            self.entries[self.next_evict].write(entry);
            self.next_evict = (self.next_evict + 1) & 7;
        }
    }
}

/// Proportional scale-bucket density for [`PreparedGpu`] reuse: 512 steps per
/// octave (`2^(1/512) ≈ 0.135%`), covering >1,400 consecutive `2^-20` drift
/// frames while keeping ceiling-scale drift within a couple of pixels on
/// high-resolution surfaces so tile-bitset arena bounds remain sound.
const PREPARED_SCALE_STEPS_PER_OCTAVE: f64 = 512.0;

/// Quantizes `scale` up to the next `1/512`-octave ceiling (`>= scale`).
/// Exact powers of two stay exact (`ratio == 1.0`).
#[inline]
fn prepared_scale_ceiling(scale: f64) -> f64 {
    if !scale.is_finite() || scale <= 0.0 {
        return scale;
    }
    let step = (scale.log2() * PREPARED_SCALE_STEPS_PER_OCTAVE).ceil();
    (step / PREPARED_SCALE_STEPS_PER_OCTAVE).exp2().max(scale)
}

struct PreparedGpu {
    content: u64,
    prep_linear: [f64; 4],
    prep_scale: f64,
    /// The outline's local bounding box, which a shader paint's frame
    /// reads. `None` when prepared for a non-shader paint.
    local_bounds: Option<Rect>,
    path: path::GpuPath,
}

impl PreparedGpu {
    /// Returns `Some(alpha)` in `(0.95, 1.0]` when `linear` is a positive
    /// scalar multiple `alpha * self.prep_linear` so the cached local-space
    /// elements/strokes and conservative R2 bounds remain sound for `linear`.
    #[inline]
    fn scale_match(
        &self,
        content: u64,
        linear: [f64; 4],
        scale: f64,
        needs_bounds: bool,
    ) -> Option<f64> {
        if self.content != content || (needs_bounds && self.local_bounds.is_none()) {
            return None;
        }
        if linear.map(f64::to_bits) == self.prep_linear.map(f64::to_bits) {
            return Some(1.0);
        }
        if !(self.prep_scale > 0.0 && scale > 0.0) {
            return None;
        }
        let alpha = scale / self.prep_scale;
        if !(0.95..=1.0).contains(&alpha) {
            return None;
        }
        let eps = 1e-11 * self.prep_scale;
        for i in 0..4 {
            if alpha.mul_add(-self.prep_linear[i], linear[i]).abs() > eps {
                return None;
            }
        }
        Some(alpha)
    }
}

/// A retained geometry entry's identity: the draw's semantic content
/// hash — elements and fill rule for a fill, plus stroke style and
/// tolerance for a stroke — its fill rule, and the raster's exact
/// linear part. Translation, surface size and clip move a placement
/// without changing the geometry, so they are not identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GeometryKey {
    content: u64,
    rule: FillRule,
    /// The raster's 2x2, bit for bit.
    linear: [u64; 4],
}

impl GeometryKey {
    fn new(content: u64, rule: FillRule, raster: Affine) -> Self {
        let [a, b, c, d, ..] = raster.as_coeffs();
        Self {
            content,
            rule,
            linear: [a, b, c, d].map(f64::to_bits),
        }
    }

    /// The map slot: a compact nonzero word the emission carries. A
    /// lookup still compares the whole key before reusing an entry
    /// under this digest, so folding zero away cannot alias a key.
    fn digest(&self) -> NonZeroU64 {
        let mut hasher = FxHasher::default();
        self.hash(&mut hasher);
        NonZeroU64::new(hasher.finish() | 1).expect("geometry digest has its low bit set")
    }
}

/// The retained form's lazy states: flattened first, winding-resolved
/// once a placement's surface grid is nonempty.
enum GeometryState {
    /// `path::flatten_segments` output under the draw's own rule.
    Flattened {
        segments: Vec<(f32, f32, f32, f32)>,
        rule: FillRule,
    },
    /// `resolve_winding` ran once: its replacement boundary rasterizes
    /// under `NonZero` in place of the flattened segments, or the
    /// unchanged input stands under its own rule.
    Resolved {
        segments: Vec<(f32, f32, f32, f32)>,
        rule: FillRule,
    },
}

impl GeometryState {
    /// The segments to rasterize and their fill rule.
    fn segments(&self) -> (&[(f32, f32, f32, f32)], FillRule) {
        match self {
            Self::Flattened { segments, rule } | Self::Resolved { segments, rule } => {
                (segments, *rule)
            }
        }
    }

    /// Run `resolve_winding` once: a replacement boundary supersedes the
    /// flattened segments — their storage is dropped, not kept beside —
    /// while an unchanged input keeps its allocation and its rule.
    fn resolve(&mut self) {
        let Self::Flattened { segments, rule } = self else {
            return;
        };
        *self = cherenkov::lowering::resolve_winding(segments, *rule)
            .into_resolved()
            .map_or_else(
                || Self::Resolved {
                    segments: std::mem::take(segments),
                    rule: *rule,
                },
                |segments| Self::Resolved {
                    segments,
                    rule: FillRule::NonZero,
                },
            );
    }
}

/// A path's flattened segments in its translation-normalized frame:
/// the outline anchored at its control-box corner, remapped by the
/// raster's linear part — sequential f64 affines, never one
/// cancellation-prone product — shifted onto positive coordinates and
/// flattened to f32. `base + raster translation` places the frame in
/// device space, so no placement's coordinates round the retained form.
struct RetainedGeometry {
    /// `linear * corner - shift`: the frame origin's device position at
    /// zero raster translation; device space is `frame + base + t`.
    base: Vec2,
    /// Frame-space bounds of the flattened segments.
    bbox: Rect,
    state: GeometryState,
}

impl RetainedGeometry {
    /// Flatten `local` — the draw's outline in its own space — into the
    /// normalized frame under `raster`'s linear part at `path::FLATTEN`.
    fn new(mut local: BezPath, raster: Affine, rule: FillRule) -> Self {
        let [a, b, c, d, ..] = raster.as_coeffs();
        let linear = Affine::new([a, b, c, d, 0.0, 0.0]);
        let control = local.control_box();
        let corner = control.origin().to_vec2();
        // The mapped box's lowest corner relative to the anchored path:
        // `shift` lands it in [1, 2) so frame coordinates stay positive.
        let size = control.size();
        let low = [
            Point::new(size.width, 0.0),
            Point::new(0.0, size.height),
            Point::new(size.width, size.height),
        ]
        .into_iter()
        .map(|p| linear * p)
        .fold(Point::ORIGIN, |m, p| Point::new(m.x.min(p.x), m.y.min(p.y)));
        let shift = Vec2::new(1.0 - low.x.floor(), 1.0 - low.y.floor());
        local.apply_affine(Affine::translate(-corner));
        local.apply_affine(Affine::translate(shift) * linear);
        let (segments, bbox) = path::flatten_segments(&local, path::FLATTEN);
        Self {
            base: (linear * corner.to_point()).to_vec2() - shift,
            bbox,
            state: GeometryState::Flattened { segments, rule },
        }
    }

    /// The frame→device offset at raster translation `t` and the frame
    /// bounds under it: `frame + base + t` is the device point.
    fn placed(&self, t: Vec2) -> (Vec2, Rect) {
        let to_device = self.base + t;
        (to_device, self.bbox + to_device)
    }

    /// Heap bytes of the retained segment allocation.
    const fn segment_bytes(&self) -> usize {
        let capacity = match &self.state {
            GeometryState::Flattened { segments, .. }
            | GeometryState::Resolved { segments, .. } => segments.capacity(),
        };
        capacity * std::mem::size_of::<(f32, f32, f32, f32)>()
    }
}

/// One retained geometry: its full key — compared before reuse,
/// replaced on a digest mismatch — its normalized segments, and the
/// epoch that last used them.
struct GeometryEntry {
    key: GeometryKey,
    geometry: RetainedGeometry,
    /// The `GeometryCache::epoch` that last touched this entry.
    used: u64,
}

/// One prepared path's rasterized coverage emission and cell texel ranges
/// inside its worker's reusable texel buffer.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct PreparedPathEmit {
    key: u64,
    emit: PathEmit,
    cells: Vec<glyph::CellTexels>,
}

/// One path preparation job queued for parallel emit.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct PathPrepJob<'a> {
    index: usize,
    key: GeometryKey,
    digest: NonZeroU64,
    outline: OutlineRef<'a>,
    placement: path::Placement,
    tolerance: f64,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
type EmittedItem = (NonZeroU64, GeometryEntry, Option<PreparedPathEmit>);

/// Reusable per-worker scratch, texel arena, and emitted outputs for
/// work-stealing parallel CPU path emission in [`prepare_geometry_batch`].
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct EmitWorker {
    scratch: path::EmitScratch,
    texels: Vec<u8>,
    outputs: Vec<(usize, Option<EmittedItem>)>,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
impl EmitWorker {
    const fn new() -> Self {
        Self {
            scratch: path::EmitScratch::new(),
            texels: Vec::new(),
            outputs: Vec::new(),
        }
    }

    const fn heap_bytes(&self) -> u64 {
        self.scratch.heap_bytes()
            + self.texels.capacity() as u64
            + (self.outputs.capacity() * size_of::<(usize, Option<EmittedItem>)>()) as u64
    }
}

/// Output of [`prepare_geometry_batch`]: either resolve-only geometry entries
/// for small batches (preserving sequential emission into the warm surface
/// scratch), or dynamically work-stolen emitted results stored across the
/// active workers in [`AnchorScratch::emit_workers`].
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
enum PreparedBatch {
    Resolved(Vec<(NonZeroU64, GeometryEntry)>),
    Emitted { active: usize },
}

/// Minimum missing-path batch size before [`prepare_geometry_batch`] runs
/// parallel `emit_resolved` with per-worker `EmitScratch` and texel buffers.
/// Smaller batches (e.g. icons on a scrolling list) only resolve geometry in
/// parallel and emit sequentially into the already-warm surface
/// `raster_scratch` and `path_arena`, avoiding worker scratch allocations.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
const PARALLEL_EMIT_MIN: usize = 64;

/// Resolves and emits one path job into the worker's reusable scratch and texel
/// buffer.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn prepare_emitted_job(
    job: &PathPrepJob<'_>,
    surface: (f64, f64),
    scratch: &mut path::EmitScratch,
    texels: &mut Vec<u8>,
) -> Result<(NonZeroU64, GeometryEntry, Option<PreparedPathEmit>), RenderError> {
    let mut geometry = RetainedGeometry::new(
        job.outline.build(job.tolerance),
        job.placement.raster,
        job.key.rule,
    );
    let [.., x, y] = job.placement.raster.as_coeffs();
    let (to_device, device_bbox) = geometry.placed(Vec2::new(x, y));
    let emitted = if let Some(grid @ (x0, y0, ..)) = path::grid(device_bbox, surface) {
        geometry.state.resolve();
        let (segments, resolved_rule) = geometry.state.segments();
        let (emit, cells, clipped) = path::emit_resolved(
            segments,
            to_device - Vec2::new(x0, y0),
            grid,
            resolved_rule,
            scratch,
            texels,
        )?;
        let mut stored = emit.translated(-job.placement.offset.x, -job.placement.offset.y);
        stored.geometry = Some(job.digest);
        let path_key = if clipped {
            job.placement.key_exact()
        } else {
            job.placement.key
        };
        Some(PreparedPathEmit {
            key: path_key,
            emit: stored,
            cells,
        })
    } else {
        None
    };
    Ok((
        job.digest,
        GeometryEntry {
            key: job.key,
            geometry,
            used: 0,
        },
        emitted,
    ))
}

/// One joined batch, kept as a symbol so Callgrind can include worker work.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
#[inline(never)]
fn prepare_geometry_batch<'a>(
    jobs: FxHashMap<GeometryKey, (usize, NonZeroU64, OutlineRef<'a>, path::Placement, f64)>,
    surface: (f64, f64),
    workers: &mut Vec<EmitWorker>,
) -> Result<PreparedBatch, RenderError> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if jobs.len() < PARALLEL_EMIT_MIN {
        let entries = jobs
            .into_par_iter()
            .map(|(key, (_, digest, outline, placement, tolerance))| {
                let mut geometry =
                    RetainedGeometry::new(outline.build(tolerance), placement.raster, key.rule);
                let [.., x, y] = placement.raster.as_coeffs();
                if path::grid(geometry.placed(Vec2::new(x, y)).1, surface).is_some() {
                    geometry.state.resolve();
                }
                (
                    digest,
                    GeometryEntry {
                        key,
                        geometry,
                        used: 0,
                    },
                )
            })
            .collect();
        return Ok(PreparedBatch::Resolved(entries));
    }
    let count = jobs.len();
    let active = rayon::current_num_threads().clamp(1, count);
    while workers.len() < active {
        workers.push(EmitWorker::new());
    }
    let mut ordered: Vec<PathPrepJob<'a>> = jobs
        .into_iter()
        .map(
            |(key, (index, digest, outline, placement, tolerance))| PathPrepJob {
                index,
                key,
                digest,
                outline,
                placement,
                tolerance,
            },
        )
        .collect();
    ordered.sort_unstable_by_key(|job| job.index);
    // Fine-grained dynamic work-stealing eliminates static-chunk stragglers
    // across heterogeneous cores or uneven path complexities without any
    // core-class discrimination.
    let batch = (count / (active * 4)).clamp(1, 8);
    let cursor = AtomicUsize::new(0);
    let ordered_ref = ordered.as_slice();
    workers[..active].par_iter_mut().try_for_each(|worker| {
        worker.texels.clear();
        worker.outputs.clear();
        loop {
            let start = cursor.fetch_add(batch, Ordering::Relaxed);
            if start >= ordered_ref.len() {
                break;
            }
            let end = (start + batch).min(ordered_ref.len());
            for (offset, job) in ordered_ref[start..end].iter().enumerate() {
                let item =
                    prepare_emitted_job(job, surface, &mut worker.scratch, &mut worker.texels)?;
                worker.outputs.push((start + offset, Some(item)));
            }
        }
        Ok(())
    })?;
    Ok(PreparedBatch::Emitted { active })
}

/// A content's retained CPU-route path geometry
/// (water-rs/waterui#3306), keyed by [`GeometryKey::digest`]: a
/// re-recorded or re-placed path reuses its flattened,
/// winding-resolved segments. Liveness reconciles only after a walk
/// that flagged or changed realizations — the entries the current
/// retained emissions' digests mark stay, the rest drop — so the live
/// set tracks current emissions, never historical placements. The
/// cache lives and dies with the content's storage.
#[derive(Default)]
pub struct GeometryCache {
    entries: FxHashMap<NonZeroU64, GeometryEntry>,
    epoch: u64,
    /// A replace or slot update dirtied the emissions behind the walk's
    /// back: reconcile after the next successful one even when it
    /// reports no change (an emptied content realizes nothing).
    reconcile: bool,
}

impl GeometryCache {
    /// Flag a reconciliation against the next successful walk's
    /// emissions.
    const fn flag_reconcile(&mut self) {
        self.reconcile = true;
    }

    /// `key`'s geometry under `digest`: an entry whose stored key
    /// matches bit for bit is reused; a miss or a digest-collision
    /// mismatch builds the normalized form. Lookup does not mark liveness.
    fn entry(
        &mut self,
        digest: NonZeroU64,
        key: GeometryKey,
        build: impl FnOnce() -> Option<RetainedGeometry>,
    ) -> Option<&mut RetainedGeometry> {
        let entry = match self.entries.entry(digest) {
            std::collections::hash_map::Entry::Occupied(slot) => {
                let entry = slot.into_mut();
                if entry.key != key {
                    *entry = GeometryEntry {
                        key,
                        geometry: build()?,
                        used: 0,
                    };
                }
                entry
            }
            std::collections::hash_map::Entry::Vacant(slot) => slot.insert(GeometryEntry {
                key,
                geometry: build()?,
                used: 0,
            }),
        };
        Some(&mut entry.geometry)
    }

    /// Reconcile liveness after a successful walk that flagged or
    /// changed a realization: a new epoch marks the digests `emissions`
    /// carry and drops unmarked entries — marking a colliding digest
    /// retains the entry, never reuses its geometry. An unflagged
    /// all-hit walk and an empty table both return without scanning.
    fn reconcile(&mut self, emissions: &[Realization<Emission>], changed: bool) {
        if !std::mem::take(&mut self.reconcile) && !changed {
            return;
        }
        if self.entries.is_empty() {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        for digest in emissions
            .iter()
            .filter_map(|e| e.data.as_ref().and_then(|e| e.geometry))
        {
            if let Some(entry) = self.entries.get_mut(&digest) {
                entry.used = epoch;
            }
        }
        self.entries.retain(|_, entry| entry.used == epoch);
    }

    /// Heap bytes: the table plus each entry's retained segments.
    fn heap_bytes(&self) -> u64 {
        (self.entries.capacity()
            * (std::mem::size_of::<(NonZeroU64, GeometryEntry)>() + size_of::<u8>())
            + self
                .entries
                .values()
                .map(|entry| entry.geometry.segment_bytes())
                .sum::<usize>()) as u64
    }
}

impl EmissionStorage {
    fn retain_gpu_paths(&mut self, ops: &[Op]) {
        self.picture_domains
            .retain(|index, _| matches!(ops.get(*index), Some(Op::BeginPicture { .. })));
        self.gpu_paths
            .retain(|index, _| matches!(ops.get(*index), Some(Op::Path { .. })));
    }

    /// Reclaim obsolete ranges after patches without rebuilding valid leaves.
    fn compact(&mut self, emissions: &mut [Realization<Emission>]) {
        if self.templates.is_empty() {
            return;
        }
        let (instances, full_instances, stops, templates, covers, refs) = emissions
            .iter()
            .filter_map(|e| e.data.as_ref())
            .fold((0, 0, 0, 0, 0, 0), |(i, f, s, t, c, r), e| {
                (
                    i + e.instances.len(),
                    f + e.full_instances.len(),
                    s + e.stops.len(),
                    t + usize::from(e.template != NO_TEMPLATE),
                    c + usize::from(e.cover.is_some()),
                    r + e.refs_len(),
                )
            });
        if self.instances.len() <= instances * 2
            && self.full_instances.len() <= full_instances * 2
            && self.stops.len() <= stops * 2
            && self.templates.len() <= templates * 2
            && self.covers.len() <= covers * 2
            && self.refs.len() <= refs * 2
        {
            return;
        }
        let mut storage = Self {
            gpu_paths: std::mem::take(&mut self.gpu_paths),
            picture_domains: std::mem::take(&mut self.picture_domains),
            geometry: std::mem::take(&mut self.geometry),
            templates: Vec::with_capacity(templates),
            covers: Vec::with_capacity(covers),
            instances: Vec::with_capacity(instances),
            full_instances: Vec::with_capacity(full_instances),
            stops: Vec::with_capacity(stops),
            refs: Vec::with_capacity(refs),
            stream_polylines: std::mem::take(&mut self.stream_polylines),
        };
        for e in emissions.iter_mut().filter_map(|e| e.data.as_mut()) {
            if e.template != NO_TEMPLATE {
                storage.templates.push(self.templates[e.template]);
                e.template = storage.templates.len() - 1;
            }
            if let Some(cover) = &mut e.cover {
                storage.covers.push(self.covers[*cover]);
                *cover = storage.covers.len() - 1;
            }
            let first = storage.instances.len();
            storage
                .instances
                .extend_from_slice(&self.instances[e.instances.clone()]);
            e.instances = first..storage.instances.len();
            let first_full = storage.full_instances.len();
            storage
                .full_instances
                .extend_from_slice(&self.full_instances[e.full_instances.clone()]);
            e.full_instances = first_full..storage.full_instances.len();
            let first = storage.stops.len();
            storage
                .stops
                .extend_from_slice(&self.stops[e.stops.clone()]);
            e.stops = first..storage.stops.len();
            if e.refs & DEFERRED_REFS != 0 {
                // A deferred `refs` has no pairs yet — nothing moves
                // (#119).
            } else {
                let first = storage.refs.len();
                storage.refs.extend_from_slice(&self.refs[e.refs_range()]);
                e.refs = Emission::pack_refs(first, storage.refs.len() - first);
            }
        }
        *self = storage;
    }
}

/// The non-varying fields of an unclipped leaf. Clip fields, affine padding,
/// mask coordinates and per-quad fields are reconstructed when composed.
#[derive(Clone, Copy)]
struct InstanceTemplate {
    /// The non-span geometry shared by this leaf's boundary quads.
    kind: u32,
    affine: [f32; 6],
    shape: Shape,
    inner: Shape,
    color: [f32; 4],
    /// Relative index into the emission's `stops` for `(grad, grad2)`, when
    /// `has_grad_stop(paint)` is true.
    grad_stop: u32,
    params: [f32; 2],
    paint: u32,
    packed: u32,
}

impl InstanceTemplate {
    fn new(inst: &Instance, stop_base: u32) -> Self {
        let mut shape = inst.shape;
        if inst.meta[0] == KIND_GLYPH {
            shape.half = [0.0, 0.0];
        }
        Self {
            kind: inst.meta[0],
            affine: inst.affine[..6]
                .try_into()
                .expect("six affine coefficients"),
            shape,
            inner: inst.inner,
            color: inst.color,
            grad_stop: if has_grad_stop(inst.meta[1]) {
                inst.grad_stop().saturating_sub(stop_base)
            } else {
                0
            },
            params: [inst.params[0], inst.params[1]],
            paint: inst.meta[1],
            packed: inst.meta[3],
        }
    }
}

/// Fields that vary within one realized leaf. Shape, placement and paint are
/// shared by all its quads, including a box's interior/border split.
#[derive(Clone, Copy)]
pub struct RetainedInstance {
    bounds: [f32; 4],
    pub(crate) uv: [f32; 2],
    kind_byte: u8,
    glyph_sub: [u8; 2],
    first_stop: u32,
}

impl RetainedInstance {
    #[inline]
    pub(crate) const fn kind(self) -> u32 {
        self.kind_byte as u32
    }

    #[cfg(test)]
    #[inline]
    #[expect(clippy::cast_possible_truncation, reason = "instance kinds fit u8")]
    pub(crate) const fn set_kind(&mut self, kind: u32) {
        self.kind_byte = kind as u8;
    }

    #[inline]
    const fn sub_offset(self) -> [f32; 2] {
        [
            self.glyph_sub[0] as f32 * (1.0 / 256.0),
            self.glyph_sub[1] as f32 * (1.0 / 256.0),
        ]
    }

    /// The instance `template` and this quad's fields describe; every
    /// field the template does not keep takes `Instance::new`'s value.
    /// Built as one literal from whole arrays: this runs once per retained
    /// quad per frame, and a slice-range copy here costs an outlined
    /// bounds-checked call plus a `memcpy` whenever the optimizer declines
    /// to inline the range indexing.
    const fn restore(self, template: &InstanceTemplate, stop_base: u32) -> Instance {
        const BLANK: Instance = Instance::new(0);
        let [a0, a1, a2, a3, a4, a5] = template.affine;
        let [u0, u1] = self.uv;
        let [p0, p1] = template.params;
        let kind = self.kind();
        let first_stop = self.first_stop + if kind == KIND_REGION { 0 } else { stop_base };
        let grad_stop = if has_grad_stop(template.paint) {
            f32::from_bits(template.grad_stop + stop_base)
        } else {
            BLANK.affine[7]
        };
        let mut shape = template.shape;
        if (self.glyph_sub[0] | self.glyph_sub[1]) != 0 {
            shape.half = self.sub_offset();
        }
        Instance {
            affine: [a0, a1, a2, a3, a4, a5, BLANK.affine[6], grad_stop],
            bounds: self.bounds,
            shape,
            inner: template.inner,
            color: template.color,
            uv: [u0, u1, BLANK.uv[2], BLANK.uv[3]],
            params: [p0, p1, BLANK.params[2], BLANK.params[3]],
            meta: [kind, template.paint, first_stop, template.packed],
        }
    }
}

/// Per-piece fields of a retained multi-piece analytic `KIND_CONVEX` leaf
/// (stroked polyline decomposition). Every piece shares one [`InstanceTemplate`]
/// for paint, opacity, affine, and clip, storing only its bounds, packed device
/// vertices (`shape`/`inner`), `uv[0..2]`, and stop offset.
#[derive(Clone, Copy)]
pub struct RetainedConvex {
    bounds: [f32; 4],
    shape: Shape,
    inner: Shape,
    uv: [f32; 2],
    first_stop: u32,
}

impl RetainedConvex {
    const fn restore(self, template: &InstanceTemplate, stop_base: u32) -> Instance {
        const BLANK: Instance = Instance::new(0);
        let [a0, a1, a2, a3, a4, a5] = template.affine;
        let [u0, u1] = self.uv;
        let [p0, p1] = template.params;
        let grad_stop = if has_grad_stop(template.paint) {
            f32::from_bits(template.grad_stop + stop_base)
        } else {
            BLANK.affine[7]
        };
        Instance {
            affine: [a0, a1, a2, a3, a4, a5, BLANK.affine[6], grad_stop],
            bounds: self.bounds,
            shape: self.shape,
            inner: self.inner,
            color: template.color,
            uv: [u0, u1, BLANK.uv[2], BLANK.uv[3]],
            params: [p0, p1, BLANK.params[2], BLANK.params[3]],
            meta: [
                template.kind,
                template.paint,
                self.first_stop + stop_base,
                template.packed,
            ],
        }
    }
}

/// `refs` flag: the emission's `(slot, epoch)` pairs are not folded
/// yet — the commit derives them at apply from the stored UVs and the
/// rasterized origins instead of a per-cell slot list the leaf would
/// have to record. The flag is only meaningful for the lowering's own
/// commit, so a stale check on an emission that still carries it
/// always misses (#119).
pub const DEFERRED_REFS: u64 = 1 << 62;

/// Whether `a` and `b` differ at most in their translation.
#[expect(
    clippy::float_cmp,
    reason = "the leaf hit check's exact transform equality, less the translation"
)]
fn same_linear(a: Affine, b: Affine) -> bool {
    let ([a0, a1, a2, a3, ..], [b0, b1, b2, b3, ..]) = (a.as_coeffs(), b.as_coeffs());
    [a0, a1, a2, a3] == [b0, b1, b2, b3]
}

/// Sentinel `Emission::template` for culled leaves that emitted zero instances.
const NO_TEMPLATE: usize = usize::MAX;

/// Per-operation device output under its sampled placement.
pub struct Emission {
    /// The lowering revision that changed this geometry or paint, including
    /// results replayed after a speculative frame rollback.
    revision: u64,
    /// The leaf's `(instance, pending raster, cell)` patches in the
    /// producing frame's `Lowering::emission_patches` (#119).
    pub(crate) pending_cells: PendingCells,
    /// `(start << 32 | len)` range into `EmissionStorage::refs`
    /// holding the `(shelf slot, band epoch)` of every atlas band the
    /// retained instances sample. `DEFERRED_REFS` marks an emission
    /// whose pairs the commit folds at apply (#119).
    pub(crate) refs: u64,
    /// Atlas texture generation and eviction clock at last verification
    /// — one compare on the hit fast path, written at realize time so a
    /// not-yet-applied emission can hit while its commit is in flight
    /// (#119).
    pub(crate) live_stamp: u64,
    template: usize,
    // Only shadows carry an occlusion key; ordinary leaves keep a small index.
    cover: Option<usize>,
    transform: Affine,
    size: [f32; 2],
    pub(crate) instances: Range<usize>,
    full_instances: Range<usize>,
    stops: Range<usize>,
    image: Option<ImageSource>,
    /// A GPU-routed leaf's coverage draw record — the placement key and
    /// everything a coverage-entry miss regenerates from — shared with
    /// the pending list of each frame that draws it. `Some` makes the
    /// emission's single retained instance the draw's anchor
    /// (water-rs/waterui#3081).
    gpu: Option<Arc<glyph::GpuDraw>>,
    /// The automatic route's decisions for a GPU leaf re-placed under it,
    /// built at its first re-placement (`Lowering::replace_gpu_leaf`).
    gpu_route: Option<RouteWindow>,
    /// A CPU-route path leaf's retained-geometry digest, kept compact so
    /// the niche shares the discriminant's word: the next reconciliation
    /// marks the entry under it. Marking never compares keys — a
    /// colliding entry is retained, not reused.
    geometry: Option<NonZeroU64>,
}

/// The automatic route's decision (`Lowering::automatic_gpu`) for a
/// retained GPU leaf's geometry on each grid size within one row or
/// column of `anchor`. The predicate reads a placed bound's grid size and
/// what [`path::GpuPath::grid_bound`] derives from it, never where the
/// grid lies, so a re-placement onto one of these sizes takes the stored
/// decision. A pure translation moves an unclipped grid's size by at most
/// one either way, so an animated leaf decides each frame without
/// re-running the capacity check.
#[derive(Clone, Copy)]
struct RouteWindow {
    anchor: [usize; 2],
    /// Bit `3 * dy + dx` holds the decision for `anchor + (dx, dy) - 1`.
    gpu: u16,
}

impl RouteWindow {
    /// The decision for a `grid` of this window, `None` outside it.
    fn decision(self, grid: [usize; 2]) -> Option<bool> {
        let offset = |axis: usize| {
            (grid[axis] + 1)
                .checked_sub(self.anchor[axis])
                .filter(|&d| d < 3)
        };
        let (dx, dy) = (offset(0)?, offset(1)?);
        Some((self.gpu >> (3 * dy + dx)) & 1 != 0)
    }
}

impl Emission {
    /// Whether every atlas band the retained UVs reference is still the
    /// band they were baked against. Between commits that evicted
    /// nothing the stored `live_stamp` short-circuits the walk; after
    /// an eviction each referenced band's epoch must still match.
    fn atlas_live(&mut self, atlas: &Atlas, refs: &[(u32, u64)]) -> bool {
        let stamp = atlas.live_stamp();
        if self.live_stamp == stamp {
            return true;
        }
        if refs
            .iter()
            .all(|&(slot, epoch)| atlas.shelf_matches(slot, epoch))
        {
            self.live_stamp = stamp;
            return true;
        }
        false
    }

    /// Cold arm of the leaf hit check: the stored stamp differs, so
    /// evictions may have reclaimed a referenced band. Kept out of
    /// line so the hit path never pays for resolving `refs`.
    #[cold]
    #[inline(never)]
    fn stale_live(&mut self, atlas: &Atlas, storage: &EmissionStorage) -> bool {
        if self.refs & DEFERRED_REFS != 0 {
            // Deferred pairs exist only until the producing frame's
            // commit — they can make no epoch claims outside it (#119).
            return false;
        }
        self.atlas_live(atlas, &storage.refs[self.refs_range()])
    }

    /// `start << 32 | len` packing for `refs`; `start` stays under
    /// `2^30`, leaving the top bits for `DEFERRED_REFS`.
    pub(crate) const fn pack_refs(start: usize, len: usize) -> u64 {
        debug_assert!(
            start < (1 << 30),
            "refs start must leave the flag bits free"
        );
        ((start as u64) << 32) | len as u64
    }

    /// The `refs` field decoded back to a usable range.
    pub(crate) const fn refs_range(&self) -> Range<usize> {
        let packed = self.refs & !DEFERRED_REFS;
        (packed >> 32) as usize..(packed >> 32) as usize + (packed & 0xFFFF_FFFF) as usize
    }

    /// Length of the `refs` range, for memory accounting.
    #[allow(dead_code)]
    pub(crate) const fn refs_len(&self) -> usize {
        (self.refs & 0xFFFF_FFFF) as usize
    }

    /// The emission's patch range in the producing frame's
    /// `Lowering::emission_patches` (#119).
    pub(crate) const fn pending_cells(&self) -> Range<usize> {
        self.pending_cells.range()
    }

    /// Whether the emission carries no pending cell patches.
    pub(crate) const fn pending_cells_empty(&self) -> bool {
        self.pending_cells.start == self.pending_cells.end
    }

    /// Frame instance index the pending-cell entries are relative to
    /// (#119).
    pub(crate) const fn cell_inst_base(&self) -> u32 {
        self.pending_cells.inst_base
    }

    /// Clear the pending-cell extent after the commit applied it (#119).
    pub(crate) const fn clear_pending_cells(&mut self) {
        self.pending_cells = PendingCells::NONE;
    }
}

/// A leaf's cell patches: the range of the producing frame's
/// `Lowering::emission_patches` its cells occupy, verbatim frame
/// indices resolved at apply and never carried past it, and
/// `inst_base`, the first frame instance slot the leaf occupied, so
/// apply and a same-frame recompose recover storage-local indices
/// without copying the patch list. The range indexes
/// `emission_patches`, not `cell_patches`: frame rollbacks truncate the
/// latter but never the former, so a leaf produced inside a
/// rolled-back speculation keeps a valid range (#119).
///
/// Every bound is a full `u32`, the width of the instance indices the
/// patches carry, so no leaf's cell count or position in the frame can
/// overflow it (water-rs/waterui#2778).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingCells {
    start: u32,
    end: u32,
    inst_base: u32,
}

impl PendingCells {
    /// No pending patches.
    pub const NONE: Self = Self {
        start: 0,
        end: 0,
        inst_base: 0,
    };

    /// The leaf whose first frame instance is `inst_base` and whose
    /// cells occupy `patches` of the frame's `emission_patches`.
    pub fn new(inst_base: u32, patches: Range<usize>) -> Self {
        Self {
            start: u32::try_from(patches.start).expect("emission patch index fits u32"),
            end: u32::try_from(patches.end).expect("emission patch index fits u32"),
            inst_base,
        }
    }

    /// The patch range, as indices into `emission_patches`.
    pub const fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// GPU resources the lowering needs to emit glyph instances.
pub struct GlyphContext<'a> {
    /// The atlas, read-only here: lookups never mutate, misses become
    /// [`PendingRaster`]s on the `Lowering`, applied serially on the
    /// render thread.
    pub atlas: &'a Atlas,
    /// `atlas.live_stamp()` captured once — the atlas is immutable for
    /// the whole lowering, so emissions compare against one value
    /// instead of repacking generation and clock per check (#119).
    pub live_stamp: u64,
    /// Registered fonts — a per-worker snapshot, so reads and the COLR
    /// cache stay lock-free.
    pub fonts: &'a FxHashMap<u64, FontData>,
    /// Registered images, for dimension lookup during lowering.
    pub images: &'a FxHashMap<u64, GpuImage>,
    /// Decoded bitmap glyph textures.
    pub bitmaps: &'a FxHashMap<super::bitmap::BitmapKey, super::GpuBitmap>,
    /// Producer bindings by layer (`cherenkov::GpuContent`): the quad
    /// each emits samples the producer's current frame.
    pub content: &'a Bindings,
}

enum GlyphVisibility {
    /// Entire run is outside the visible rect.
    Culled,
    /// Entire run is inside (or culling does not apply).
    AllVisible,
    /// Run straddles the visible rect under an axis-aligned transform;
    /// quantized device origins outside `[min_x, max_x, min_y, max_y]` are culled.
    OriginBounds([f64; 4]),
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::suboptimal_flops,
    reason = "pixel coordinates fit exact i64/f64 range and (& 255) is 0..=255; avoiding libm fma"
)]
fn split_bilinear_origin(v: f64) -> (f64, f32) {
    let q = (v * 256.0 + 0.5).floor();
    if q.is_finite() && q.abs() < 4.5e15 {
        let qi = q as i64;
        (
            (qi >> 8) as f64,
            f32::from((qi & 255) as u8) * (1.0 / 256.0),
        )
    } else {
        let i = (q * (1.0 / 256.0)).floor();
        let f = ((q - i * 256.0) as i64 & 255) as u8;
        (i, f32::from(f) * (1.0 / 256.0))
    }
}

/// Computes the device-space quad bounds `[x0, y0, x1, y1]` and fractional
/// bilinear subpixel origin `[fx, fy]` for a glyph scaled from its cached
/// strike by `quad_scale = actual_size / cached_size >= 1.0`.
#[inline]
#[expect(
    clippy::suboptimal_flops,
    reason = "avoid libm fma on baseline x86-64 in per-glyph quad emission"
)]
fn scaled_bilinear_quad(
    ox: f64,
    oy: f64,
    entry: glyph::Entry,
    quad_scale: f64,
) -> ([f32; 4], [f32; 2]) {
    let (ix, fx) = split_bilinear_origin(ox + f64::from(entry.left) * quad_scale);
    let (iy, fy) = split_bilinear_origin(oy + f64::from(entry.top) * quad_scale);
    let pad = 0.5 * quad_scale - 0.5;
    let x1 = (ix + f64::from(fx) + f64::from(entry.w) * quad_scale + pad).ceil();
    let y1 = (iy + f64::from(fy) + f64::from(entry.h) * quad_scale + pad).ceil();
    (
        [f32_f64(ix), f32_f64(iy), f32_f64(x1), f32_f64(y1)],
        [fx, fy],
    )
}

/// Producer bindings by layer.
type Bindings = FxHashMap<LayerId, super::gpu_content::Binding>;

/// One surface's lowering output: the raster counts plus every deferred
/// atlas insert and COLR cache update, in lowering order, for the render
/// thread to commit before encoding.
#[derive(Default)]
pub struct Lowered {
    /// Source commands resolved this frame.
    pub commands: u32,
    /// Layers with new device realizations.
    pub layers: u32,
    /// Glyphs rasterized during the lowering.
    pub glyphs: u32,
    /// Path rasters during the lowering (cache misses).
    pub paths: u32,
    /// Deferred rasters, in lowering order.
    pub pending: Vec<PendingRaster>,
    /// Path cell texels the `PendingRaster::Path` byte ranges index.
    pub path_arena: Vec<u8>,
    /// `uv.xy` patches: `(instance, pending index, cell index)`.
    pub cell_patches: Vec<(u32, u32, u32)>,
    /// The producing emission's view of the same triples, indexed by
    /// `Emission::pending_cells` — survives the frame rollbacks that
    /// truncate `cell_patches` (#119).
    pub emission_patches: Vec<(u32, u32, u32)>,
    /// `uv.zw` patches: `(instance, pending index)`.
    pub mask_patches: Vec<(u32, u32)>,
    /// Local images this frame renders (#84), innermost first.
    pub realize: Vec<super::projective::Realize>,
    /// Local images this frame composes, cached or realized.
    pub composed: Vec<LocalKey>,
    /// True when at least one volatile `Op::Glyphs` leaf skipped
    /// `EmissionStorage` retention this frame, so `replay_pins` must pin
    /// placed `KIND_GLYPH` instances directly from `surf.frame.instances`.
    pub has_volatile_glyphs: bool,
}

/// What the renderer knows about one backdrop group this frame.
#[derive(Clone, Copy, Debug)]
pub struct BackdropGroupInfo {
    /// The registered filter chain's key, when the group is filtered.
    pub filter: Option<FilterKey>,
    /// The filter chain's footprint bound; `None` only when the registry
    /// lost the entry (an internal error a sampled group reports).
    pub footprint: Option<filtrate_core::Footprint>,
    /// The group's capture spec (scale and level count).
    pub spec: cherenkov::BackdropSpec,
}

/// The per-region capture overhead in captured pixels: a separated pair
/// merges only while its bounding box wastes fewer pixels than this.
/// Measured on lavapipe (#117): frame GPU time fits
/// `c + a·regions + b·pixels` with `a` indistinguishable from zero
/// (at most ~123 px of work at σ = 8), so the threshold is that bound
/// rounded up to a power of two.
const OVERHEAD_PX: u64 = 128;

/// Groups with more members than this use one union region: the O(n²)
/// clustering pass is bounded, and the union is always a correct answer.
const MAX_CLUSTER_MEMBERS: usize = 64;

/// One cluster's bounding box and the member indices (into the caller's
/// rect list) it contains.
#[derive(Debug, PartialEq, Eq)]
pub struct Cluster {
    /// The cluster's axis-aligned bounding box (`x, y, w, h`).
    pub bbox: [u32; 4],
    /// Indices into the input rect list, in input order.
    pub members: Vec<u32>,
}

fn area(r: [u32; 4]) -> u64 {
    u64::from(r[2]) * u64::from(r[3])
}

fn bbox(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    let x0 = a[0].min(b[0]);
    let y0 = a[1].min(b[1]);
    let x1 = (a[0] + a[2]).max(b[0] + b[2]);
    let y1 = (a[1] + a[3]).max(b[1] + b[3]);
    [x0, y0, x1 - x0, y1 - y0]
}

/// Clusters aproned member rects into capture regions: agglomerative
/// merge on `cost(cluster) = area(bbox) + overhead`, always taking the
/// lowest-waste pair while `waste < overhead` — overlapping or touching
/// rects (waste ≤ 0) always merge. Deterministic: ties break on the
/// lowest first index. `rects` is in member paint order.
fn cluster(rects: &[[u32; 4]], overhead: u64) -> Vec<Cluster> {
    if rects.len() > MAX_CLUSTER_MEMBERS {
        let mut u = rects[0];
        for &r in &rects[1..] {
            u = bbox(u, r);
        }
        return vec![Cluster {
            bbox: u,
            #[expect(
                clippy::cast_possible_truncation,
                reason = "member count is bounded by the caller's layer count"
            )]
            members: (0..rects.len() as u32).collect(),
        }];
    }
    let mut clusters: Vec<Cluster> = rects
        .iter()
        .enumerate()
        .map(|(i, &r)| Cluster {
            bbox: r,
            #[expect(
                clippy::cast_possible_truncation,
                reason = "member count is bounded by the caller's layer count"
            )]
            members: vec![i as u32],
        })
        .collect();
    loop {
        let mut best: Option<(u64, usize, usize)> = None;
        for i in 0..clusters.len() {
            for j in (i + 1)..clusters.len() {
                let u = bbox(clusters[i].bbox, clusters[j].bbox);
                // Signed waste would need care at u64 bounds; saturating
                // keeps `waste < overhead` correct (waste < 0 merges).
                let waste = area(u).saturating_sub(area(clusters[i].bbox) + area(clusters[j].bbox));
                // Overlapping or touching rects merge unconditionally;
                // a bbox area comparison cannot see an L-shaped overlap.
                let [a, b] = [clusters[i].bbox, clusters[j].bbox];
                let touch = a[0] <= b[0] + b[2]
                    && b[0] <= a[0] + a[2]
                    && a[1] <= b[1] + b[3]
                    && b[1] <= a[1] + a[3];
                if touch {
                    if best.is_none() {
                        best = Some((0, i, j));
                    }
                } else if waste < overhead && best.is_none_or(|(w, _, _)| waste < w) {
                    best = Some((waste, i, j));
                }
            }
        }
        let Some((_, i, j)) = best else {
            break;
        };
        let mut merged = clusters.remove(j);
        let a = &mut clusters[i];
        a.bbox = bbox(a.bbox, merged.bbox);
        a.members.append(&mut merged.members);
    }
    clusters
}

/// The plan for one backdrop group: the capture point (its first member
/// in paint order), the clustered capture regions and every member's
/// device bounds for its sampling composite.
struct BackdropPlan {
    /// The first member layer in paint order — its entry emits the capture.
    first: LayerId,
    /// The capture spec: regions are on the capture grid, whose texel `i`
    /// covers the device interval `[i/s, (i+1)/s)`, and aligned to the
    /// deepest level's grid when the group keeps levels.
    spec: cherenkov::BackdropSpec,
    /// The union of members' clip bounds before the footprint apron.
    union: Rect,
    /// Each member's aproned rect (`A_i`) in paint order — the
    /// clustering input.
    aproned: Vec<(LayerId, Rect)>,
    /// The capture regions in capture texels, one per cluster; the
    /// single-region case is exactly the union rect of the old plan.
    regions: Vec<[u32; 4]>,
    /// Each member layer's plan entry.
    members: FxHashMap<LayerId, MemberEntry>,
    /// The member paint-order counter: `ord` is the union field's fold
    /// order and its earlier-member tie-break.
    next_ord: u32,
}

/// One backdrop member's plan entry.
#[derive(Clone, Copy)]
struct MemberEntry {
    /// The member's device-space clip bounds — its `size` input and the
    /// draw bound's base.
    bounds: Rect,
    /// The member layer's local-to-device transform: the space its clip
    /// is declared in, which an effect shader's `px.local` reads back.
    transform: Affine,
    /// The composite's draw bound: `bounds` inflated by `r(n) + outer +
    /// 1` for a union-field member, `bounds` unchanged otherwise.
    draw: Rect,
    /// The member's capture region index.
    region: u32,
    /// The member's index in the union record run (paint order).
    ord: u32,
    /// The member record run's base `Stop` index in `Frame::stops`;
    /// `None` on a plain member.
    union: Option<u32>,
    /// The member's own clip record for the union field — `Some` when
    /// its group has a union field or it draws an `outer` band.
    record: Option<DeviceClip>,
    /// The member's outer extent, device pixels.
    outer: f32,
    /// The member effect's sampling reach, device pixels.
    reach: f32,
    /// Optional member emission in straight linear Display P3 RGB plus
    /// scalar emission strength; `[0.0; 4]` when unset.
    emission: [f32; 4],
}

/// Reusable state for anchor planning and capture emission, owned by the
/// surface and lent to each lowering so its capacity carries across
/// frames.
/// Single-entry lowering cache for repeated identical rounded-rect drop shadows.
#[derive(Clone, Copy)]
struct CachedShadowMaskHit {
    flat_half: [f32; 2],
    scale: f32,
    max_uv: [f32; 2],
    uv: [f32; 2],
    pending: Option<u32>,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct StreamedMeta {
    layer: LayerId,
    cmd_range: Range<usize>,
    inst_range: Range<usize>,
    tier_range: Range<usize>,
    color_range: super::present::ColorRange,
    vertex_flags: u8,
    has_analytic_path: bool,
    has_opaque_interior: bool,
    opaque_area: f32,
    transform: Affine,
    stream_rev: u64,
    was_replaced: bool,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
enum StreamChunkEntry {
    Streamed(StreamedMeta),
    Fallback(LayerId),
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
#[derive(Default)]
struct StreamWorkerChunk {
    instances: InstanceBuf,
    commands: Vec<super::damage::Command>,
    tier_scratch: Vec<TierPromotion>,
    entries: Vec<StreamChunkEntry>,
    acc: Option<ParallelLayerAcc>,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
impl StreamWorkerChunk {
    fn clear(&mut self) {
        self.instances.clear();
        self.commands.clear();
        self.tier_scratch.clear();
        self.entries.clear();
        self.acc = None;
    }

    const fn heap_bytes(&self) -> u64 {
        (self.instances.capacity() * size_of::<Instance>()
            + self.commands.capacity() * size_of::<super::damage::Command>()
            + self.tier_scratch.capacity() * size_of::<TierPromotion>()
            + self.entries.capacity() * size_of::<StreamChunkEntry>()) as u64
    }
}

#[derive(Default)]
pub(super) struct AnchorScratch {
    /// The layers the surface's groups anchor at.
    refs: FxHashSet<LayerId>,
    /// Each anchor's compositing canvas (`None` at the surface level) and
    /// paint-order index.
    pos: FxHashMap<LayerId, (Option<LayerId>, usize)>,
    /// Each anchored group's members as `(group, canvas, paint order)`,
    /// pushed in paint order.
    members: Vec<(u64, Option<LayerId>, usize)>,
    /// `(anchor, group)` capture links, sorted for range lookup.
    links: Vec<(LayerId, u64)>,
    /// The layers that show nothing, and which of them the walk skips.
    hidden: HiddenLayers,
    /// Glyph keys admitted during the current lowering, before atlas commit,
    /// so repeated misses within the same frame reuse one pending raster.
    pending_glyphs: FxHashMap<glyph::GlyphKey, u32>,
    /// Shadow mask keys admitted during the current lowering, before atlas commit.
    pending_shadow_masks: FxHashMap<glyph::ShadowMaskKey, u32>,
    /// Single-entry lookup cache for repeated identical shadow geometries within one frame.
    last_shadow_mask: Option<([u32; 4], Option<CachedShadowMaskHit>)>,
    /// Reusable device-space segment buffer for long analytic polylines so
    /// validation and emission run in a single transform/sqrt pass.
    polyline_segs: Vec<PolylineSeg>,
    /// Reusable per-worker scratch, texel staging and output slots for parallel
    /// CPU path emission in [`prepare_geometry_batch`].
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    emit_workers: Vec<EmitWorker>,
    /// Reusable per-worker chunk buffers for parallel sibling streaming in
    /// [`Lowering::try_stream_children_parallel`].
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    stream_chunks: Vec<StreamWorkerChunk>,
}

impl AnchorScratch {
    fn clear(&mut self) {
        self.refs.clear();
        self.pos.clear();
        self.members.clear();
        self.links.clear();
        self.hidden.clear();
        self.pending_glyphs.clear();
        self.pending_shadow_masks.clear();
        self.last_shadow_mask = None;
        self.polyline_segs.clear();
    }

    /// Collects `groups`' anchor layers into the scratch `clear` emptied.
    fn prepare(&mut self, groups: &FxHashMap<u64, BackdropGroupInfo>) {
        debug_assert!(self.refs.is_empty(), "the walk clears the scratch first");
        self.refs
            .extend(groups.values().filter_map(|info| info.spec.anchor_layer()));
    }

    pub(super) fn heap_bytes(&self) -> u64 {
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let emit_worker_bytes: u64 = self
            .emit_workers
            .iter()
            .map(EmitWorker::heap_bytes)
            .sum::<u64>()
            + (self.emit_workers.capacity() * size_of::<EmitWorker>()) as u64
            + self
                .stream_chunks
                .iter()
                .map(StreamWorkerChunk::heap_bytes)
                .sum::<u64>()
            + (self.stream_chunks.capacity() * size_of::<StreamWorkerChunk>()) as u64;
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        let emit_worker_bytes = 0u64;
        (self.refs.capacity() * size_of::<LayerId>()
            + self.pos.capacity() * size_of::<(LayerId, (Option<LayerId>, usize))>()
            + self.members.capacity() * size_of::<(u64, Option<LayerId>, usize)>()
            + self.links.capacity() * size_of::<(LayerId, u64)>()
            + self.pending_glyphs.capacity() * size_of::<(glyph::GlyphKey, u32)>()
            + self.pending_shadow_masks.capacity() * size_of::<(glyph::ShadowMaskKey, u32)>()
            + self.polyline_segs.capacity() * size_of::<PolylineSeg>()) as u64
            + self.hidden.heap_bytes()
            + emit_worker_bytes
    }
}

/// One open isolation's record on [`Lowering::isolations`]: the scope's
/// declared composite inputs (enough to reopen it identically), the
/// scratch depth it draws into, and the enclosing state its tail
/// restores.
/// A layer or group filter carried on an open [`Isolation`].
#[derive(Clone, Copy)]
struct LayerFilter {
    id: cherenkov::FilterId,
    /// Layer-local-to-target transform when the filter runs in
    /// [`cherenkov::FilterSpace::Local`]; `None` for
    /// [`cherenkov::FilterSpace::Device`].
    transform: Option<Affine>,
}

impl LayerFilter {
    const fn device(id: cherenkov::FilterId) -> Self {
        Self {
            id,
            transform: None,
        }
    }

    fn for_node(
        id: cherenkov::FilterId,
        space: cherenkov::FilterSpace,
        layer_transform: Affine,
    ) -> Self {
        Self {
            id,
            transform: match space {
                cherenkov::FilterSpace::Device => None,
                cherenkov::FilterSpace::Local => Some(layer_transform),
                other => unreachable!("unsupported FilterSpace variant: {other:?}"),
            },
        }
    }
}

struct Isolation {
    /// The clip the scope's body draws under.
    inner_clip: Option<DeviceClip>,
    filter: Option<LayerFilter>,
    opacity: f32,
    blend: cherenkov::BlendMode,
    /// The scope's declared space; `storage` resolves it at open.
    space: cherenkov::BlendSpace,
    /// The scratch depth index this scope draws into.
    scratch: usize,
    /// The scratch's resolved storage space: the declared `space` for a
    /// semantic or translucent level, the enclosing level's otherwise.
    storage: cherenkov::BlendSpace,
    /// The clip in force outside the scope, restored before the
    /// composite emits.
    outer_clip: Option<DeviceClip>,
    /// `member_outer_clip` in force outside the scope.
    outer_member_clip: Option<DeviceClip>,
    /// `frame.passes.len()` when the scope's segment opened.
    passes_start: usize,
    /// `frame.instances.len()` when the scope's segment opened: the
    /// tight region is measured over these.
    inst_start: usize,
    /// `frame.filter_scopes.len()` when the scope opened.
    filters_start: usize,
    /// `capture_isolation` in force outside the scope.
    saved_capture: bool,
    /// `semantic_target` in force outside the scope.
    saved_target: Target,
    /// `looked_through_scratches` in force outside the scope.
    saved_scratches: Vec<(usize, usize)>,
}

impl Isolation {
    /// Whether a part boundary may split the scope's segments across
    /// engine parts: opacity 1, `Normal` blend, linear storage, and either
    /// no filter — the scopes `run_clipped` opens, which composite
    /// identically to drawing their items under the intersected coverage —
    /// or a pure coordinate remap, which commutes with the source-over of
    /// the segments: the filtered whole is the filtered segments composed
    /// in paint order, up to edge filtering. Each segment's scope filters
    /// in the same device space (the filter's parameters are device-space
    /// and the scratch covers the surface).
    fn splittable(&self) -> bool {
        self.filter
            .is_none_or(|filter| filter.id.is_coordinate_remap())
            && self.opacity >= 1.0
            && self.blend == cherenkov::BlendMode::Normal
            && self.storage == cherenkov::BlendSpace::Linear
    }
}

mod picture;

/// Retained local images available to nested picture composition.
pub struct PictureInputs<'a> {
    pub retained: &'a FxHashMap<LayerId, Vec<super::projective::Entry>>,
    pub inputs: &'a super::projective::Inputs,
    /// Asked what a picture image will commit before it is admitted.
    device: &'a wgpu::Device,
    pub available: u64,
    selected: Option<FxHashMap<LocalKey, bool>>,
    /// Picture images this walk realizes, in realization order.
    pub realize: Vec<super::projective::Realize>,
    /// Picture images this walk composes.
    pub composed: Vec<LocalKey>,
    /// O(1) membership index mirroring [`Self::composed`].
    pub(super) composed_set: FxHashSet<LocalKey>,
}

/// The lowering walk state for one surface frame.
#[expect(
    clippy::struct_excessive_bools,
    reason = "lowering walk tracks independent orthogonal per-walk state flags"
)]
pub struct Lowering<'a> {
    /// Present only when the surface's content holds a picture, so
    /// picture-free walks carry no picture state.
    pub pictures: Option<PictureInputs<'a>>,
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    pub(super) preparation: Option<&'a super::PreparationPool>,
    frame: &'a mut Frame,
    anchor_scratch: &'a mut AnchorScratch,
    /// Path emission buffers, owned by the surface so their capacity
    /// carries across frames.
    raster_scratch: &'a mut path::EmitScratch,
    width: f32,
    height: f32,
    transform: Affine,
    /// Unsnapped world-to-content transform propagated to child layers so
    /// nested animating transforms compose exactly before snapping at draw/clip.
    exact_transform: Affine,
    /// Whether an enclosing layer's transform or scroll track is running;
    /// content then snaps its translation to the ¼-pixel grid.
    animating: bool,
    // The margin depends only on the transform's linear coefficients. Keep
    // their exact bits so signed zero and non-finite inputs retain semantics.
    margin: Option<([u64; 4], f64)>,
    clip: Option<DeviceClip>,
    /// Cached 2-stop clip record base index in `self.frame.stops`, reused
    /// across consecutive instances under the same clip. Cleared on any frame
    /// rollback.
    clip_stop: Option<u32>,
    depth: usize,
    glyphs: u32,
    paths: u32,
    /// `(instance, pending, cell)` triples whose `uv.xy` are set when the
    /// render thread stores the pending path's cells — frame-scoped:
    /// entries name frame instance slots and die with them on rollbacks.
    pub(crate) cell_patches: Vec<(u32, u32, u32)>,
    /// The same triples keyed to the emission that produced them — the
    /// list `Emission::pending_cells` ranges index. Frame rollbacks
    /// truncate `cell_patches` but leave this intact, so a pending
    /// emission produced inside a rolled-back scope can still resolve
    /// its cell origins at apply (#119).
    pub(crate) emission_patches: Vec<(u32, u32, u32)>,
    /// `(instance, pending)` pairs whose `uv.zw` are set when the render
    /// thread stores the pending clip mask.
    pub(crate) mask_patches: Vec<(u32, u32)>,

    /// The open range's bound mask texture key; `None` for the dummy view.
    /// Kept in sync with `clip` by `set_clip`.
    mask_key: Option<u64>,
    /// The current clip's pending mask raster index, if any.
    mask_pending: Option<u32>,
    /// The clip in force outside the innermost layer clip of the
    /// current target — a member layer's ancestors in the enclosing
    /// target, `None` inside a fresh scratch whose composite applies
    /// those ancestors itself. The layer walk refreshes it to `clip`
    /// at each layer boundary, `run_clipped`'s merge arms set it to the
    /// pre-merge clip and its isolate arms to `None`, and every scratch
    /// opening (`isolate_direct`, `silhouette_scope`) takes it to `None`
    /// for the body's lifetime — all restoring it afterwards. A union
    /// member's sample instance carries it, so the instance never names
    /// a clip mask `mask_pending` does not hold and never multiplies an
    /// ancestor coverage the composite applies again.
    member_outer_clip: Option<DeviceClip>,
    /// Atlas writes and cache updates to commit, in lowering order.
    pub(crate) pending: Vec<PendingRaster>,
    /// The texel arena `pending`'s path cells index — per batch, so per
    /// worker when lowering runs in parallel.
    pub(crate) path_arena: Vec<u8>,
    /// Path identities admitted during this lowering, before atlas commit.
    /// A second use must replay the admitted layout as well as its texels.
    pending_paths: FxHashMap<u64, u32>,
    /// Per-`command_run` miss flags (`bit 0` = path geometry miss,
    /// `bit 1` = glyph miss).
    run_misses: u8,
    pub commands_lowered: u32,
    pub layers_composed: u32,
    /// Backdrop groups planned before lowering.
    backdrops: FxHashMap<u64, BackdropPlan>,
    /// The planning walk's paint-order counter.
    plan_order: usize,
    /// The `FilterKey` of each filtered group's capture chain.
    backdrop_filters: FxHashMap<u64, FilterKey>,
    /// Set when a capture ran inside the current isolation: the enclosing
    /// scratch must then cover the full surface so its texel origin is
    /// `(0, 0)` for the capture's composite.
    capture_isolation: bool,
    /// Scratch depths a backdrop capture looks through — pass-through
    /// and translucent levels alike — outer first, each with
    /// `passes_start`, the length of `frame.passes` when the level
    /// opened.
    looked_through_scratches: Vec<(usize, usize)>,
    /// The looked-through scratches that hold draws before the current
    /// capture: a buffer reused across captures instead of a bitmask —
    /// isolation depth is unbounded, so a fixed-width bitmask could
    /// lose a level — keeping its capacity between captures.
    painted_scratches: Vec<usize>,
    /// The nearest semantic isolation's target the capture copies from.
    semantic_target: Target,
    /// The storage space of the enclosing level, innermost last; the
    /// active walk's [`root_space`](Self::root_space) is the implicit base.
    space_stack: Vec<cherenkov::BlendSpace>,
    /// The space of the active walk's root target: the surface's storage
    /// space during [`Lowering::run`], the picture's pass space while
    /// realizing a retained picture, or `Linear` for local and plane walks.
    root_space: cherenkov::BlendSpace,
    /// The open isolations, outermost first: each entry carries the
    /// scope's declared composite and the walk state its tail restores,
    /// so a part boundary can close and reopen them
    /// (`Lowering::next_part`).
    isolations: Vec<Isolation>,
    /// The engine part surface-level passes draw into.
    part: u32,
    /// The layers promoted to system planes this frame: their content is
    /// not drawn.
    promoted: Vec<LayerId>,
    /// The subset of `promoted` a new engine part opens after — the
    /// plan's `opens_part`, so the walk emits exactly `parts()` passes.
    opens: Vec<LayerId>,
    /// The storage space of each scratch target by depth index: a
    /// level that composites in isolation keeps its declared space
    /// (semantic or translucent), a pass-through level the parent space,
    /// or the opening level's for shadow and capture scopes.
    scratch_space: Vec<cherenkov::BlendSpace>,
    /// Each backdrop capture texture's storage space (the semantic
    /// target it copies), by group id.
    capture_space: FxHashMap<u64, cherenkov::BlendSpace>,
    /// The projective layer whose local image this walk renders, with the
    /// transform replacing its placement (layer space to texels); `None`
    /// when the walk renders the surface from the tree root.
    local: Option<(LayerId, Affine)>,
    /// The target the walk's root draws into.
    root_target: Target,
    /// Projective layers composed into this walk's raster, by layer.
    projected: FxHashMap<LayerId, Placement>,
    /// Projective composites emitted so far: speculative opacity
    /// pass-through never folds across one.
    projective_draws: u32,
    /// The surface size: a local walk lowers onto its image's size, the
    /// surface walk onto this.
    surface: (u32, u32),
    /// The device's coverage binding limit when it can run the GPU
    /// coverage route's compute passes, `None` when it cannot — the route
    /// consults it at [`Self::path`] (issue #2543) and the automatic
    /// predicate sizes paths against it (water-rs/waterui#2544).
    compute: Option<CoverageLimit>,
    /// Number of GPU coverage draws queued in `self.pending` during this pass.
    /// Zero on the first draw so single-path retained scenes pay no arena math.
    gpu_draws: u32,
    /// Conservative cumulative GPU coverage arena bytes queued once more than
    /// one GPU draw is active (water-rs/waterui#5450).
    gpu_arena_bytes: u64,
    /// Optional precomputed unclipped device-space bounds for the leaf
    /// currently being realized, forwarded to [`super::damage::Command`].
    command_bounds: [f32; 4],
    /// Whether the currently lowered layer has been replaced or re-transformed
    /// for several consecutive frames, so pure analytic solid leaves skip
    /// writing throwaway entries into `EmissionStorage`.
    layer_volatile: bool,
    /// True when a volatile `Op::Glyphs` leaf skipped `EmissionStorage`.
    pub(crate) has_volatile_glyphs: bool,
    /// Set by streaming glyph lowering if a glyph carries a per-glyph
    /// transform (`g.transform.is_some()`), triggering rollback to the
    /// retained path without pre-scanning `run.glyphs` in `can_stream_directly`.
    stream_needs_retained: bool,
    pub(crate) coverage_route: path::CoverageRoute,
}

impl<'a> Lowering<'a> {
    /// Starts a lowering into `frame` for a `width` × `height` surface.
    #[expect(clippy::cast_precision_loss, reason = "surface sizes fit f32")]
    pub fn new(
        frame: &'a mut Frame,
        size: (u32, u32),
        anchor_scratch: &'a mut AnchorScratch,
        raster_scratch: &'a mut path::EmitScratch,
        compute: Option<CoverageLimit>,
    ) -> Self {
        // Each walk clears `anchor_scratch` before it plans.
        Self {
            pictures: None,
            frame,
            anchor_scratch,
            raster_scratch,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            preparation: None,
            width: size.0 as f32,
            height: size.1 as f32,
            transform: Affine::IDENTITY,
            exact_transform: Affine::IDENTITY,
            animating: false,
            margin: None,
            clip: None,
            clip_stop: None,
            mask_key: None,
            mask_pending: None,
            member_outer_clip: None,
            depth: 0,
            glyphs: 0,
            paths: 0,
            cell_patches: Vec::new(),
            emission_patches: Vec::new(),
            mask_patches: Vec::new(),
            pending: Vec::new(),
            path_arena: Vec::new(),
            pending_paths: FxHashMap::default(),
            run_misses: 0,
            commands_lowered: 0,
            layers_composed: 0,
            backdrops: FxHashMap::default(),
            plan_order: 0,
            backdrop_filters: FxHashMap::default(),
            capture_isolation: false,
            looked_through_scratches: Vec::new(),
            painted_scratches: Vec::new(),
            semantic_target: Target::Part(0),
            part: 0,
            promoted: Vec::new(),
            opens: Vec::new(),
            space_stack: Vec::new(),
            root_space: cherenkov::BlendSpace::Linear,
            isolations: Vec::new(),
            scratch_space: Vec::new(),
            capture_space: FxHashMap::default(),
            local: None,
            root_target: Target::Part(0),
            projected: FxHashMap::default(),
            projective_draws: 0,
            surface: size,
            compute,
            gpu_draws: 0,
            gpu_arena_bytes: 0,
            command_bounds: super::damage::UNSET_BOUNDS,
            layer_volatile: false,
            has_volatile_glyphs: false,
            stream_needs_retained: false,
            coverage_route: path::CoverageRoute::Automatic,
        }
    }

    /// Accounts for any pre-populated GPU draws carried into `self.pending`.
    #[cold]
    #[inline(never)]
    pub(crate) fn sync_pending_gpu_arena(&mut self) {
        let mut draws = 0_u32;
        let mut bytes = 0_u64;
        for raster in &self.pending {
            if let PendingRaster::GpuPath { draw, .. } = raster {
                draws = draws.saturating_add(1);
                bytes = bytes.saturating_add(super::gpu_cov::block_bytes(&draw.path.bound));
            }
        }
        self.gpu_draws = draws;
        self.gpu_arena_bytes = bytes;
    }

    /// Reuse only the scalar margin, never a command's device realization.
    fn margin(&mut self, transform: Affine) -> f64 {
        let [a, b, c, d, _, _] = transform.as_coeffs();
        let linear = [a, b, c, d].map(f64::to_bits);
        if let Some((cached, value)) = self.margin
            && cached == linear
        {
            return value;
        }
        let value = aa_margin(transform);
        self.margin = Some((linear, value));
        value
    }

    /// Glyphs rasterized during this lowering.
    pub const fn glyphs_rasterized(&self) -> u32 {
        self.glyphs
    }

    /// Paths rasterized during this lowering (cache misses).
    pub const fn paths_rasterized(&self) -> u32 {
        self.paths
    }

    /// Lowers a surface's sampled [`SurfaceTree`] and its clear colour
    /// into the frame. `caches` holds each layer's render-side content.
    /// Plans every backdrop group: paint-order walk collecting each
    /// member's device-space clip bounds, then the capture regions — each
    /// member's aproned rect `A_i` (bounds ∪ reach on the capture grid,
    /// inflated by the filter footprint's apron in capture texels, plus
    /// one texel for the bilinear taps of a reduced capture; on a
    /// levelled group, every deeper level's read footprint inflated by
    /// the filter's apron)
    /// integer-rounded and clipped to the grid's extent, clustered by the
    /// `cluster` cost model into one or more regions. A group that ends up
    /// with one region produces exactly the union rect this planning
    /// always made.
    fn plan_backdrops(
        &mut self,
        tree: &SurfaceTree,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        bindings: &Bindings,
    ) -> Result<(), RenderError> {
        self.anchor_scratch.prepare(groups);
        self.anchor_scratch.hidden.begin(tree.has_hidden_layers());
        self.plan_order = 0;
        let start = self.start(tree);
        self.plan_layer(
            start,
            (tree, bindings),
            groups,
            Affine::IDENTITY,
            None,
            self.root_space,
        )?;
        // Union-field members need the group's full membership before
        // their footprints and bounds inflate: the union fold's `r(n)`
        // depends on the member count. Rebuild each touched plan's
        // footprint union and aproned rects and write the member record
        // runs into `frame.stops`.
        for plan in self.backdrops.values_mut() {
            plan_union(plan, &mut self.frame.stops)?;
        }
        let (width, height) = (f64::from(self.width), f64::from(self.height));
        for (gid, plan) in &mut self.backdrops {
            let footprint = groups
                .get(gid)
                .and_then(|info| info.footprint)
                .ok_or_else(|| {
                    RenderError::Render(format!("backdrop group {gid} has no footprint bound"))
                })?;
            Self::plan_backdrop_regions(plan, footprint, width, height)?;
        }
        self.plan_anchors(tree)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "region coordinates are finite, non-negative and below the surface size"
    )]
    fn plan_backdrop_regions(
        plan: &mut BackdropPlan,
        footprint: filtrate_core::Footprint,
        width: f64,
        height: f64,
    ) -> Result<(), RenderError> {
        let s = f64::from(plan.spec.scale().get());
        let levels = plan.spec.levels().get();
        // The capture grid's extent in texels: `⌈len · s⌉`.
        let (w, h) = ((width * s).ceil(), (height * s).ceil());
        // A reduced capture is sampled bilinearly at `p · s`: an edge
        // pixel's second tap lies one texel past the member's rect on
        // the grid, so level 0's footprint covers that texel too.
        let taps = if plan.spec.scale().is_full() {
            0.0
        } else {
            1.0
        };
        // A member's device rect aproned on the capture grid in whole
        // texels, `None` when it is empty or clipped fully off it:
        // every level's read footprint, in level-0 texels, inflated
        // by the filter's `apron` so each filtered texel any level
        // reads is computed from uncut filter input — a member's
        // result never depends on the other members.
        let aproned = |r: Rect, apron: f64| -> Option<[u32; 4]> {
            // Level 0: the member rect plus the bilinear taps.
            let a = apron + taps;
            let mut x0 = r.x0.mul_add(s, -a).floor().max(0.0);
            let mut y0 = r.y0.mul_add(s, -a).floor().max(0.0);
            let mut x1 = r.x1.mul_add(s, a).ceil().min(w);
            let mut y1 = r.y1.mul_add(s, a).ceil().min(h);
            // Levels 1..n: a bilinear read at level `k` taps level-k
            // texels `floor(q·s/2^k − 0.5)` through `+1`, and level-k
            // texel `t` reduces capture texels `[2^k·t, 2^k·(t+1))`.
            for k in 1..levels {
                let div = f64::from(1u32 << k);
                x0 = x0
                    .min((r.x0 * s / div - 0.5).floor().mul_add(div, -apron))
                    .max(0.0);
                y0 = y0
                    .min((r.y0 * s / div - 0.5).floor().mul_add(div, -apron))
                    .max(0.0);
                x1 = x1
                    .max(((r.x1 * s / div - 0.5).floor() + 2.0).mul_add(div, apron))
                    .min(w);
                y1 = y1
                    .max(((r.y1 * s / div - 0.5).floor() + 2.0).mul_add(div, apron))
                    .min(h);
            }
            // The region's origin sits on the deepest level's grid so
            // level `k` texel `(i, j)` covers capture texels
            // `[2^k·i, 2^k·(i+1))`; its far edge stays grid-clipped.
            let grid = f64::from(1u32 << (levels - 1));
            x0 = (x0 / grid).floor() * grid;
            y0 = (y0 / grid).floor() * grid;
            x1 = ((x1 / grid).ceil() * grid).min(w);
            y1 = ((y1 / grid).ceil() * grid).min(h);
            (x1 > x0 && y1 > y0).then_some([
                x0 as u32,
                y0 as u32,
                (x1 - x0) as u32,
                (y1 - y0) as u32,
            ])
        };
        if footprint.extent.partial_cmp(&0.5) != Some(std::cmp::Ordering::Less) {
            return Err(RenderError::Unsupported(names::BACKDROP_FOOTPRINT));
        }
        let (uw, uh) = (plan.union.width(), plan.union.height());
        if uw.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
            || uh.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
        {
            plan.regions = Vec::new();
            return Ok(());
        }
        // The footprint resolves against the capture's size in texels;
        // the filter's apron, in capture texels.
        let extent = uw.max(uh) * s;
        let a = (f64::from(footprint.extent).mul_add(extent, f64::from(footprint.pixels))
            / 2.0f64.mul_add(-f64::from(footprint.extent), 1.0))
        .ceil();
        // Relative-extent filters make the apron depend on the region
        // size, so per-cluster regions are not guaranteed identical:
        // they stay a single union region (a rule, not an error).
        if footprint.extent > 0.0 {
            plan.regions = aproned(plan.union, a).into_iter().collect();
            for (i, _) in &plan.aproned {
                plan.members.entry(*i).and_modify(|e| e.region = 0);
            }
            return Ok(());
        }
        // Integer aproned rects per member, in paint order. Members
        // fully outside the surface take no region index.
        let rects: Vec<(LayerId, Option<[u32; 4]>)> = plan
            .aproned
            .iter()
            .map(|(id, r)| (*id, aproned(*r, a)))
            .collect();
        let have: Vec<usize> = (0..rects.len()).filter(|&i| rects[i].1.is_some()).collect();
        let clusters = cluster(
            &have
                .iter()
                .map(|&i| rects[i].1.unwrap())
                .collect::<Vec<_>>(),
            OVERHEAD_PX,
        );
        plan.regions = clusters.iter().map(|c| c.bbox).collect();
        for (r, c) in clusters.iter().enumerate() {
            for &m in &c.members {
                let id = rects[have[m as usize]].0;
                plan.members.entry(id).and_modify(|e| e.region = r as u32);
            }
        }
        Ok(())
    }

    /// Validates every anchored group's member range. A member can be any
    /// layer painting after the anchor in the anchor's compositing canvas;
    /// anchored groups never fall back to a capture at the member.
    fn plan_anchors(&mut self, tree: &SurfaceTree) -> Result<(), RenderError> {
        let result = self.plan_anchors_inner(tree);
        if result.is_err() {
            self.anchor_scratch.links.clear();
        }
        result
    }

    fn plan_anchors_inner(&mut self, tree: &SurfaceTree) -> Result<(), RenderError> {
        let scratch = &mut *self.anchor_scratch;
        // Groups in ascending id, each group's members in paint order:
        // paint-order indices are unique, so the unstable sort is exact.
        scratch
            .members
            .sort_unstable_by_key(|&(gid, _, order)| (gid, order));
        let mut start = 0;
        while let Some(&(gid, _, _)) = scratch.members.get(start) {
            let end = start + scratch.members[start..].partition_point(|m| m.0 == gid);
            let members = &scratch.members[start..end];
            start = end;
            let anchor = self.backdrops[&gid]
                .spec
                .anchor_layer()
                .expect("only anchored groups record members");
            if anchor == tree.root() {
                return Err(RenderError::Unsupported(names::BACKDROP_ANCHOR_AT_ROOT));
            }
            if tree.projective_pose(anchor).is_some() {
                return Err(RenderError::Unsupported(names::BACKDROP_ANCHOR_PROJECTIVE));
            }
            let Some(&(anchor_canvas, anchor_order)) = scratch.pos.get(&anchor) else {
                return Err(RenderError::Unsupported(
                    if tree.layers().any(|(id, _)| id.raw() == anchor.raw()) {
                        names::BACKDROP_MEMBER_OUTSIDE_ANCHOR_CANVAS
                    } else {
                        names::BACKDROP_UNKNOWN_ANCHOR
                    },
                ));
            };
            for &(_, canvas, order) in members {
                if canvas == anchor_canvas && order > anchor_order {
                    continue;
                }
                return Err(RenderError::Unsupported(if canvas == anchor_canvas {
                    names::BACKDROP_MEMBER_BEFORE_ANCHOR
                } else {
                    names::BACKDROP_MEMBER_OUTSIDE_ANCHOR_CANVAS
                }));
            }
            scratch.links.push((anchor, gid));
        }
        scratch
            .links
            .sort_unstable_by_key(|&(anchor, gid)| (anchor.raw(), gid));
        Ok(())
    }

    /// Enters layer `id` on the hidden-layer planning: it hides when it
    /// shows nothing and is not the local root, whose opacity and blend
    /// apply where its image composes. A promoted plane, a layer opening a
    /// part and a producer's frame are drawn outside the walk's raster, so
    /// the hidden layers around them are walked; outside every hidden layer
    /// there is none to walk, and nothing is looked up.
    fn plan_hidden(&mut self, id: LayerId, node: &cherenkov::LayerNode, bindings: &Bindings) {
        let local_root = self.local.is_some_and(|(root, _)| root == id);
        let hidden = &mut self.anchor_scratch.hidden;
        hidden.enter(id, !local_root && node.shows_nothing());
        if hidden.in_hidden()
            && (self.promoted.contains(&id)
                || self.opens.contains(&id)
                || bindings.contains_key(&id))
        {
            hidden.keep();
        }
    }

    /// One layer of the planning walk, mirroring `layer`'s transform
    /// math: the clip sits in `parent * node.transform` space, children in
    /// `parent * node.content_transform()` space. A projective layer's
    /// members plan in its own local walk.
    ///
    /// It also finds the layers that show nothing, which the drawing walk
    /// skips unless something beneath one is needed outside it: a capture
    /// point, a projected image, a promoted plane or a producer's frame.
    fn plan_layer(
        &mut self,
        id: LayerId,
        (tree, bindings): (&SurfaceTree, &Bindings),
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        parent: Affine,
        canvas: Option<LayerId>,
        space: cherenkov::BlendSpace,
    ) -> Result<(), RenderError> {
        if self.projects(id, tree) {
            self.anchor_scratch.hidden.keep();
            return Ok(());
        }
        let node = tree.layer(id);
        self.plan_order += 1;
        let order = self.plan_order;
        // A tree with no layer that shows nothing has none to plan.
        let hiding = self.anchor_scratch.hidden.is_active();
        if hiding {
            self.plan_hidden(id, node, bindings);
        }
        if !self.anchor_scratch.refs.is_empty() && self.anchor_scratch.refs.contains(&id) {
            self.anchor_scratch.pos.insert(id, (canvas, order));
            self.anchor_scratch.hidden.anchor(id);
        }
        let (transform, children) = self.placement(id, node, parent);
        if let Some(sample) = &node.backdrop {
            self.plan_backdrop_member(id, node, sample, groups, transform, (canvas, order))?;
        }
        // A semantically isolating layer — filtered, blended or in a
        // space unlike its parent level's — is its children's compositing
        // canvas; other layers share their parent's.
        let (own_space, space_isolates) = match node.blend_space {
            Some(declared) if declared != space => (declared, true),
            _ => (space, false),
        };
        let canvas = if node.filter.is_some()
            || node.blend != cherenkov::BlendMode::Normal
            || space_isolates
        {
            Some(id)
        } else {
            canvas
        };
        for child in &node.children {
            self.plan_layer(
                *child,
                (tree, bindings),
                groups,
                children,
                canvas,
                own_space,
            )?;
        }
        if hiding {
            self.anchor_scratch.hidden.leave(id);
        }
        Ok(())
    }

    /// Plans backdrop member `id`: its capture group's footprint and region
    /// record, and whether its group anchors it at `canvas` and `order`.
    fn plan_backdrop_member(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        sample: &cherenkov::BackdropSample,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        transform: Affine,
        (canvas, order): (Option<LayerId>, usize),
    ) -> Result<(), RenderError> {
        let g = sample.group().raw();
        if !groups.contains_key(&g) {
            return Err(RenderError::Render(format!(
                "layer {id:?} samples unknown backdrop group {:?}",
                sample.group()
            )));
        }
        let clip = node
            .clip
            .as_ref()
            .ok_or(RenderError::Unsupported(names::BACKDROP_UNCLIPPED))?;
        let member = clip_device_bounds(transform, clip)?;
        let reach = sample.effect().map(effect_reach).transpose()?;
        // The capture region covers every member's reach; the member's
        // own bounds stay uninflated for its composite and size input.
        let footprint = member.inflate(
            f64::from(reach.unwrap_or(0.0)),
            f64::from(reach.unwrap_or(0.0)),
        );
        let spec = groups[&g].spec;
        let outer = sample.outer_extent().get();
        let emission = sample.member_emission();
        if !emission.into_iter().all(f32::is_finite) {
            return Err(RenderError::Render(
                "backdrop emission has a non-finite entry".into(),
            ));
        }
        // A union-field member's own clip is a group datum the
        // composite reads back through the union records in `stops`:
        // its analytic shape and inverse must exist — a path clip has
        // none (`backdrop-effect-sdf-path`), and neither does a
        // degenerate one (`backdrop-union-degenerate-member`).
        let record = (spec.union_field().is_some() || outer > 0.0)
            .then(|| {
                box_shape(clip)
                    .map_err(|e| match e {
                        RenderError::Unsupported(names::PATH) => {
                            RenderError::Unsupported(names::BACKDROP_EFFECT_SDF_PATH)
                        }
                        other => other,
                    })?
                    .ok_or(RenderError::Unsupported(
                        names::BACKDROP_UNION_DEGENERATE_MEMBER,
                    ))
                    .map(|boxed| DeviceClip {
                        inv: (transform * boxed.extra).inverse(),
                        shape: boxed.shape,
                        aligned_rect: None,
                        mask: None,
                    })
            })
            .transpose()?;
        let plan = self.backdrops.entry(g).or_insert_with(|| BackdropPlan {
            first: id,
            spec,
            union: footprint,
            aproned: Vec::new(),
            regions: Vec::new(),
            members: FxHashMap::default(),
            next_ord: 0,
        });
        plan.union = plan.union.union(footprint);
        plan.aproned.push((id, footprint));
        let plan_first = plan.first;
        let ord = plan.next_ord;
        plan.next_ord += 1;
        plan.members.insert(
            id,
            MemberEntry {
                bounds: member,
                transform,
                draw: member,
                region: 0,
                ord,
                union: None,
                record,
                outer,
                reach: reach.unwrap_or(0.0),
                emission,
            },
        );
        let anchored = spec.anchor_layer().is_some();
        if anchored {
            self.anchor_scratch.members.push((g, canvas, order));
        }
        let captures_here = !anchored && plan_first == id;
        self.anchor_scratch.hidden.member(g, captures_here);
        Ok(())
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[cold]
    #[inline(never)]
    fn prepare_stream_parallel(
        &self,
        caches: &mut FxHashMap<LayerId, ContentData>,
        fonts_gen: u64,
    ) {
        let mut unverified_cmds = 0_usize;
        for content in caches.values() {
            if content.stream_verified != Some(fonts_gen)
                && let Some(pic) = content.stream.as_ref()
            {
                unverified_cmds += pic.display_list().len();
            }
        }
        if unverified_cmds >= 4096
            && let Some(pool) = self.preparation.and_then(super::PreparationPool::get)
        {
            use rayon::prelude::*;
            let targets: Vec<LayerId> = caches
                .iter()
                .filter_map(|(&id, content)| {
                    (content.stream_verified != Some(fonts_gen) && content.stream.is_some())
                        .then_some(id)
                })
                .collect();
            let verified: Vec<bool> = pool.install(|| {
                targets
                    .par_iter()
                    .map(|id| {
                        let cmds = caches[id]
                            .stream
                            .as_ref()
                            .expect("filtered to Some")
                            .display_list()
                            .commands();
                        can_stream_no_glyphs(cmds)
                    })
                    .collect()
            });
            for (id, ok) in targets.into_iter().zip(verified) {
                if ok && let Some(content) = caches.get_mut(&id) {
                    content.stream_verified = Some(fonts_gen);
                }
            }
        }
    }

    /// Prepares every layer's retained content once for the frame's walks.
    ///
    /// # Errors
    /// A [`RenderError`] for content the lowering cannot prepare.
    pub fn prepare(
        &mut self,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        text: &cherenkov::TextLayouts,
        fonts_gen: u64,
    ) -> Result<bool, RenderError> {
        let mut pictures = false;
        let auto_route = self.coverage_route == path::CoverageRoute::Automatic;
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if auto_route && caches.len() >= 4 && self.preparation.is_some() {
            self.prepare_stream_parallel(caches, fonts_gen);
        }
        for content in caches.values_mut() {
            if let Some(pic) = content.stream.as_ref() {
                let list = pic.display_list();
                if auto_route
                    && (content.stream_verified == Some(fonts_gen)
                        || can_stream_directly(list.commands(), glyphs.fonts))
                {
                    content.stream_verified = Some(fonts_gen);
                    self.commands_lowered +=
                        u32::try_from(list.len()).expect("command count fits u32");
                    continue;
                }
                content.stream_rejected = true;
                content.flush_stream();
            }
            let prepared = content.retained.prepare(
                &mut super::prepared::Lowerer {
                    fonts: glyphs.fonts,
                    images: glyphs.images,
                    pending: &mut self.pending,
                },
                text,
            )?;
            self.commands_lowered += prepared.commands;
            pictures |= prepared.pictures;
        }
        Ok(pictures)
    }

    /// Lowers a surface's sampled tree and its clear colour into the
    /// frame, placing the projective layers composed into the surface
    /// from `projected`. Each layer `plan` promotes (paint order) is left
    /// to its system plane: its content is not drawn, and a promoted layer
    /// the plan opens a part after ends the current engine part.
    ///
    /// # Errors
    /// A [`RenderError`] for content or state the lowering cannot render.
    #[expect(clippy::too_many_arguments, reason = "one surface walk's inputs")]
    pub fn run(
        &mut self,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        (clear, storage): (WorkingColor, cherenkov::BlendSpace),
        glyphs: &GlyphContext<'_>,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        projected: FxHashMap<LayerId, Placement>,
        plan: &super::planes::Plan,
    ) -> Result<(), RenderError> {
        let [r, g, b, a] = clear.components;
        // The parts store the surface's storage space, their clear too.
        self.root_space = storage;
        let mut clear = [r * a, g * a, b * a, a];
        if storage == cherenkov::BlendSpace::SrgbEncoded {
            clear = encode_clear_srgb(clear);
        }
        self.raster(self.surface);
        self.walk(
            tree,
            caches,
            glyphs,
            groups,
            (None, Target::Part(0), Some(clear)),
            projected,
            plan,
        )
    }

    /// Lowers projective layer `layer`'s local image into `target`: its
    /// subtree under `local_to_texel` (layer space to texels) on a raster
    /// of `size` texels cleared to transparent, with its content, clip and
    /// filter but not its opacity or blend, which apply when the image
    /// composes. Nested projective layers compose from `projected`.
    ///
    /// # Errors
    /// A [`RenderError`] for content or state the lowering cannot render.
    #[expect(clippy::too_many_arguments, reason = "one local walk's inputs")]
    pub fn run_local(
        &mut self,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        (layer, local_to_texel, target): (LayerId, Affine, LocalKey),
        size: (u32, u32),
        projected: FxHashMap<LayerId, Placement>,
    ) -> Result<(), RenderError> {
        self.root_space = cherenkov::BlendSpace::Linear;
        self.raster(size);
        self.walk(
            tree,
            caches,
            glyphs,
            groups,
            (
                Some((layer, local_to_texel)),
                Target::Projected(target),
                Some([0.0; 4]),
            ),
            projected,
            // Promotion splits surface-level passes; a local image has none.
            &super::planes::Plan::default(),
        )
    }

    /// Captures a leaf's recorded pixels before its outer properties apply.
    pub fn run_plane(
        &mut self,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        layer: LayerId,
        domain: super::planes::static_layer::Domain,
    ) -> Result<(), RenderError> {
        self.root_space = cherenkov::BlendSpace::Linear;
        self.raster(domain.size);
        self.walk(
            tree,
            caches,
            glyphs,
            groups,
            (
                Some((layer, domain.raster().inverse())),
                Target::Plane(layer),
                Some([0.0; 4]),
            ),
            FxHashMap::default(),
            &super::planes::Plan::default(),
        )
    }

    /// Sets the raster the next walk lowers onto.
    #[expect(clippy::cast_precision_loss, reason = "raster sizes fit f32")]
    const fn raster(&mut self, size: (u32, u32)) {
        self.width = size.0 as f32;
        self.height = size.1 as f32;
    }

    /// One walk from the start layer into `root_target`.
    #[expect(clippy::too_many_arguments, reason = "one walk's inputs")]
    fn walk(
        &mut self,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        groups: &FxHashMap<u64, BackdropGroupInfo>,
        (local, root_target, clear): (Option<(LayerId, Affine)>, Target, Option<[f32; 4]>),
        projected: FxHashMap<LayerId, Placement>,
        plan: &super::planes::Plan,
    ) -> Result<(), RenderError> {
        self.local = local;
        self.root_target = root_target;
        self.semantic_target = root_target;
        self.projected = projected;
        self.promoted = plan.planes.iter().map(|p| p.layer).collect();
        self.opens = plan.opens_part().collect();
        self.part = 0;
        self.transform = Affine::IDENTITY;
        self.exact_transform = Affine::IDENTITY;
        self.animating = false;
        self.set_clip(None);
        self.backdrops.clear();
        self.anchor_scratch.clear();
        self.backdrop_filters = groups
            .iter()
            .filter_map(|(g, info)| info.filter.map(|key| (*g, key)))
            .collect();
        self.plan_backdrops(tree, groups, glyphs.content)?;
        let scratch = &mut *self.anchor_scratch;
        scratch.hidden.resolve(&scratch.links);
        self.begin_pass(root_target, clear);
        self.layer(self.start(tree), tree, caches, glyphs)?;
        self.finish_pass();
        Ok(())
    }

    /// The frame lowered so far.
    pub const fn frame(&self) -> &Frame {
        self.frame
    }

    /// Builds `key`'s mip chain after pass `pass`, its realization's last.
    pub fn push_mips(&mut self, pass: usize, key: LocalKey) {
        self.frame.mips.push((pass, key));
    }

    /// The layer the walk starts at.
    fn start(&self, tree: &SurfaceTree) -> LayerId {
        self.local.map_or_else(|| tree.root(), |(id, _)| id)
    }

    /// Whether `id` composes by projection into this walk's raster:
    /// projective, and not the layer whose local image the walk renders.
    fn projects(&self, id: LayerId, tree: &SurfaceTree) -> bool {
        self.local.is_none_or(|(root, _)| root != id) && tree.projective_pose(id).is_some()
    }

    /// `(transform, content transform)` of `node` under `parent`: the
    /// local root renders under its texel transform, never its pose.
    fn placement(
        &self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        parent: Affine,
    ) -> (Affine, Affine) {
        match self.local {
            Some((root, local)) if root == id => (
                local,
                if matches!(self.root_target, Target::Plane(_))
                    || (node.scroll_offset.x == 0.0 && node.scroll_offset.y == 0.0)
                {
                    local
                } else {
                    local * Affine::translate(-node.scroll_offset)
                },
            ),
            _ => {
                let t = parent * node.transform;
                let c = if node.scroll_offset.x == 0.0 && node.scroll_offset.y == 0.0 {
                    t
                } else {
                    t * Affine::translate(-node.scroll_offset)
                };
                (t, c)
            }
        }
    }

    /// Ends the open draw range at the current source boundary.
    fn end_segment(&mut self) {
        self.end_segment_at(self.frame.instances.len());
    }

    #[expect(
        clippy::inline_always,
        reason = "keep current-length calls as cheap as the original unsplit hot path"
    )]
    #[inline(always)]
    fn end_segment_at(&mut self, end: usize) {
        let Some(open) = &mut self.frame.open else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "instance counts fit u32 in practice"
        )]
        let end = end as u32;
        if end > open.seg_start {
            open.ranges.push(DrawRange {
                source: open.source,
                image: open.image.clone(),
                mask: open.mask,
                pipeline: open.pipeline,
                variant: open.variant,
                instances: open.seg_start..end,
                gpu: None,
            });
            open.maybe_coverage &= open.pipeline == PipelineKind::SrcOver
                && matches!(open.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
                && open.source.is_none()
                && open.image.is_none()
                && open.mask.is_none();
            open.seg_start = end;
        }
    }

    /// The storage space of `target`: scratch and capture textures keep
    /// the space recorded when their level or group opened.
    fn target_space(&self, target: Target) -> cherenkov::BlendSpace {
        match target {
            // Root walk targets store the active walk's `root_space`;
            // scratch and capture passes track their own space.
            Target::Part(_) | Target::Projected(_) | Target::Plane(_) => self.root_space,
            Target::Scratch(k) => self
                .scratch_space
                .get(k)
                .copied()
                .unwrap_or(cherenkov::BlendSpace::Linear),
            Target::Backdrop { group, .. } => self
                .capture_space
                .get(&group)
                .copied()
                .unwrap_or(cherenkov::BlendSpace::Linear),
        }
    }

    /// The target of the level currently being drawn into: the walk's
    /// current engine part or its projective root, or the innermost
    /// isolation's scratch.
    const fn current_target(&self) -> Target {
        if self.depth == 0 {
            match self.root_target {
                Target::Part(_) => Target::Part(self.part),
                target => target,
            }
        } else {
            Target::Scratch(self.depth - 1)
        }
    }

    /// Ends the current engine part at a promoted layer's paint position and
    /// starts the next one, transparent, for everything painted above it.
    ///
    /// A part boundary inside splittable isolations splits each enclosing
    /// scope: its already-drawn segment composites into the current part,
    /// and the scope reopens over the new part with a fresh scratch pass,
    /// so its tail composites the second segment there. A clip-only
    /// composite is identical to drawing each item under the intersected
    /// coverage, so that split is exact; a coordinate-remap filter scope
    /// filters each segment in the same device space, which composes to the
    /// filtered whole up to edge filtering ([`Isolation::splittable`]).
    ///
    /// # Panics
    /// When lowering is inside an isolation that is not splittable or a
    /// projective local image: eligibility keeps every promoted layer at
    /// the surface level, so this is an engine defect.
    fn next_part(&mut self) {
        // The clip state the body draws under at the boundary: clips the
        // body merged in place since the innermost scope opened are not on
        // the stack, and the walk unwinds them itself after the boundary.
        let (clip, member_outer_clip) = (self.clip, self.member_outer_clip);
        let mut split = Vec::new();
        while self.depth > 0 {
            let innermost = self
                .isolations
                .last()
                .filter(|entry| entry.scratch == self.depth - 1 && entry.splittable());
            assert!(
                innermost.is_some(),
                "a promoted layer must composite at the surface level"
            );
            split.push(self.close_isolation());
        }
        assert!(
            matches!(self.semantic_target, Target::Part(_)),
            "a promoted layer must composite at the surface level"
        );
        self.part += 1;
        self.semantic_target = Target::Part(self.part);
        self.begin_pass(Target::Part(self.part), Some([0.0; 4]));
        // Each scope reopens under the clip state it first opened under,
        // which a clip merged in place between two scopes narrows past the
        // enclosing scope's own clip.
        for entry in split.into_iter().rev() {
            self.set_clip(entry.outer_clip);
            self.member_outer_clip = entry.outer_member_clip;
            self.open_isolation(
                entry.inner_clip,
                entry.filter,
                entry.opacity,
                entry.blend,
                entry.space,
            );
        }
        self.set_clip(clip);
        self.member_outer_clip = member_outer_clip;
    }

    /// The storage space of the level currently being drawn into.
    #[inline]
    fn current_space(&self) -> cherenkov::BlendSpace {
        self.space_stack.last().copied().unwrap_or(self.root_space)
    }

    fn begin_pass(&mut self, target: Target, clear: Option<[f32; 4]>) {
        self.finish_pass();
        let space = self.target_space(target);
        if self.frame.compact_glyphs.is_active()
            && (!self.frame.passes.is_empty()
                || target != Target::Part(0)
                || clear.is_none()
                || space != cherenkov::BlendSpace::Linear)
        {
            self.frame.materialize_compact_glyphs();
        }
        self.frame.open = Some(OpenPass {
            // Only scratch images choose storage from their drawn colors.
            // Output parts are classified separately and projected images
            // keep their explicit format. Their reads retain float precision.
            color_range: if matches!(target, Target::Scratch(_)) {
                clear.map_or(super::present::ColorRange::Standard, |color| {
                    super::content_range::working(color, 1.0)
                })
            } else {
                super::present::ColorRange::HighDynamicRange
            },
            target,
            clear,
            space,
            source: None,
            image: None,
            mask: None,
            pipeline: PipelineKind::SrcOver,
            variant: ShaderVariant::Simple,
            backdrop_copy: None,
            capture: None,
            ranges: self.frame.ranges_pool.pop().unwrap_or_default(),
            seg_start: instance_index(self.frame.instances.len()),
            maybe_coverage: matches!(target, Target::Part(_)),
            has_opaque_interior: false,
            opaque_area: 0.0,
            has_analytic_path: false,
            vertex_flags: if matches!(target, Target::Part(_))
                || (matches!(target, Target::Scratch(_))
                    && self.local.is_none()
                    && self.depth == self.isolations.len()
                    && self.isolations.iter().all(|iso| iso.filter.is_none()))
            {
                OPEN_CULLABLE
            } else {
                0
            },
        });
        // Any replaced pass ended without its entries; drop them.
        self.frame.tier_scratch.clear();
        // A masked clip can span passes; the new pass binds its texture.
        self.set_mask(self.mask_key);
    }

    fn finish_pass(&mut self) {
        self.finish_pass_at(self.frame.instance_len());
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface size is a small positive float"
    )]
    #[expect(
        clippy::inline_always,
        reason = "keep current-length calls as cheap as the original unsplit hot path"
    )]
    #[inline(always)]
    fn finish_pass_at(&mut self, end: usize) {
        self.end_segment_at(end);
        if let Some(mut open) = self.frame.open.take() {
            let use_coverage_order = open.maybe_coverage
                && open.has_opaque_interior
                && ((open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) != 0
                    || open.opaque_area >= self.width * self.height * 0.25);
            if open.has_analytic_path && !open.maybe_coverage {
                demote_simple_ranges(&mut open.ranges);
            }
            let mut tier_ranges = [Range::default(), Range::default()];
            // Entries at or past `end` belong to a speculative batch's
            // inner pass (promote_isolation), finalized separately on a
            // scratch target that never draws in coverage order.
            if !self.frame.tier_scratch.is_empty() {
                let end_index = instance_index(end);
                let mut entries = std::mem::take(&mut self.frame.tier_scratch);
                let cut = entries
                    .iter()
                    .position(|entry| entry.src_index >= end_index)
                    .unwrap_or(entries.len());
                if cut != 0 && use_coverage_order {
                    for tier in 0u32..2 {
                        let start = instance_index(self.frame.instances.len());
                        for entry in &entries[..cut] {
                            if entry.tier != tier + 1 {
                                continue;
                            }
                            let mut dst = Instance::new(KIND_POLYGON);
                            dst.affine = entry.affine;
                            dst.bounds = entry.bounds;
                            dst.shape = entry.shape;
                            dst.color = entry.color;
                            dst.params = entry.params;
                            dst.meta = [KIND_POLYGON, PAINT_SOLID, entry.src_index, tier + 1];
                            self.frame.instances.push_ref(&dst);
                            // The polygon covers the octagon this fill would
                            // have drawn; the low bits tell vs_opaque to
                            // skip it (write-only patch avoids GPU readback).
                            self.frame.instances.patch_meta3(
                                entry.src_index as usize,
                                entry.orig_meta3 | (tier + 1),
                            );
                        }
                        tier_ranges[usize::try_from(tier).unwrap_or(usize::MAX)] =
                            start..instance_index(self.frame.instances.len());
                    }
                    check_instance_bound(self.frame.instances.len());
                }
                entries.clear();
                self.frame.tier_scratch = entries;
            }
            let region = match open.target {
                Target::Part(_) | Target::Projected(_) | Target::Plane(_) => {
                    [0, 0, self.width as u32, self.height as u32]
                }
                // Scratch regions are tightened in `isolate` once the
                // pass's instance bboxes are known.
                Target::Scratch(_) => [0, 0, 0, 0],
                // A capture pass covers its planned region.
                Target::Backdrop {
                    group: g,
                    region: r,
                } => self
                    .backdrops
                    .get(&g)
                    .and_then(|plan| plan.regions.get(r as usize))
                    .copied()
                    .unwrap_or([0, 0, 0, 0]),
            };
            if let Some(capture) = open.capture
                && capture.levels > 1
            {
                self.frame
                    .reduces
                    .push((self.frame.passes.len(), capture.levels));
            }
            let hoisted_waves = if use_coverage_order
                && open.ranges.len() >= 4
                && matches!(open.target, Target::Part(_))
                && open
                    .ranges
                    .iter()
                    .any(|r| r.variant == ShaderVariant::Shadow)
            {
                compute_hoisted_waves(
                    &open.ranges,
                    &self.frame.instances,
                    &mut self.frame.hoist_simple_bboxes,
                )
            } else {
                Vec::new()
            };
            self.frame.passes.push(Pass {
                color_range: open.color_range,
                target: open.target,
                clear: open.clear,
                ranges: open.ranges,
                region,
                space: open.space,
                backdrop_copy: open.backdrop_copy,
                capture: open.capture,
                tier_ranges,
                has_opaque_interior: use_coverage_order,
                has_analytic_path: open.has_analytic_path,
                vertex_flags: open.vertex_flags,
                hoisted_waves,
            });
        }
    }

    /// Starts a new draw range when `source` changes.
    fn set_source(&mut self, source: Option<Source>) {
        debug_assert!(source.is_none() || !self.frame.compact_glyphs.is_active());
        if self.frame.open.as_ref().is_some_and(|o| o.source != source) {
            self.end_segment();
            if let Some(open) = &mut self.frame.open {
                open.source = source;
            }
        }
    }

    /// Starts a new draw range when the bound image texture changes.
    #[expect(
        clippy::inline_always,
        reason = "keep ordinary image identity changes as cheap as the original Copy path"
    )]
    #[inline(always)]
    fn set_image(&mut self, image: Option<ImageSource>) {
        debug_assert!(image.is_none() || !self.frame.compact_glyphs.is_active());
        if self.frame.open.as_ref().is_some_and(|o| o.image != image) {
            self.end_segment();
            if let Some(open) = &mut self.frame.open {
                open.image = image;
            }
        }
    }

    /// Starts a new draw range when the pipeline variant changes.
    fn set_pipeline(&mut self, pipeline: PipelineKind) {
        debug_assert!(pipeline == PipelineKind::SrcOver || !self.frame.compact_glyphs.is_active());
        if self
            .frame
            .open
            .as_ref()
            .is_some_and(|o| o.pipeline != pipeline)
        {
            self.end_segment();
            if let Some(open) = &mut self.frame.open {
                open.pipeline = pipeline;
            }
        }
    }

    /// Sets the current clip and the open range's bound mask texture.
    /// `mask_key`/`mask_pending` derive from the clip, so the per-instance
    /// path only reads scalars.
    fn set_clip(&mut self, clip: Option<DeviceClip>) {
        self.clip = clip;
        let mask = clip.and_then(|c| c.mask);
        self.mask_key = match mask {
            Some(ClipMask::Texture(_, key)) => Some(key),
            _ => None,
        };
        self.mask_pending = match mask {
            Some(ClipMask::Pending(_, p)) => Some(p),
            _ => None,
        };
        self.set_mask(self.mask_key);
    }

    /// Starts a new draw range when the bound mask texture changes.
    #[expect(
        clippy::inline_always,
        reason = "a compare on the hot push_instance path"
    )]
    #[inline(always)]
    fn set_mask(&mut self, mask: Option<u64>) {
        debug_assert!(mask.is_none() || !self.frame.compact_glyphs.is_active());
        if self.frame.open.as_ref().is_some_and(|o| o.mask != mask) {
            self.end_segment();
            if let Some(open) = &mut self.frame.open {
                open.mask = mask;
            }
        }
    }

    /// Starts a new draw range when `inst` needs a different shader
    /// variant from the open range's.
    fn set_variant(&mut self, inst: &Instance) {
        let Some(open) = &self.frame.open else {
            return;
        };
        let variant = variant_after(open.variant, inst, &self.frame.stops);
        if open.variant != variant {
            self.end_segment();
            if let Some(open) = &mut self.frame.open {
                open.variant = variant;
            }
        }
    }

    /// Tracks whether the open pass carries opaque solid interiors (for
    /// `coverage_order`) or analytic convex/polyline instances (which read
    /// vertices from instance storage and must not use `fs_simple`).
    #[expect(
        clippy::float_cmp,
        clippy::inline_always,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::suboptimal_flops,
        reason = "exact opacity gate, nonnegative u16 flag bitmask, and no libm fmaf on baseline x86-64"
    )]
    #[inline(always)]
    fn accumulate_opaque(open: &mut OpenPass, inst: &Instance, kind: u32) {
        if inst.meta[1] == PAINT_SOLID && inst.color[3] * inst.params[1] == 1.0 {
            let need_area = (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) == 0;
            match kind {
                KIND_FILL => {
                    open.has_opaque_interior = true;
                    if need_area {
                        let bw = (inst.bounds[2] - inst.bounds[0]).max(0.0);
                        let bh = (inst.bounds[3] - inst.bounds[1]).max(0.0);
                        let det = (inst.affine[0] * inst.affine[3]
                            - inst.affine[1] * inst.affine[2])
                            .abs();
                        open.opaque_area += bw * bh * det;
                    }
                }
                KIND_SPAN | KIND_REGION => {
                    open.has_opaque_interior = true;
                    if need_area {
                        let bw = (inst.bounds[2] - inst.bounds[0]).max(0.0);
                        let bh = (inst.bounds[3] - inst.bounds[1]).max(0.0);
                        open.opaque_area += bw * bh;
                    }
                }
                KIND_CONVEX if (inst.uv[1] as u32 & 1) != 0 => {
                    open.has_opaque_interior = true;
                    if need_area {
                        let bw = (inst.bounds[2] - inst.bounds[0]).max(0.0);
                        let bh = (inst.bounds[3] - inst.bounds[1]).max(0.0);
                        open.opaque_area += bw * bh;
                    }
                }
                _ => {}
            }
        }
    }

    #[expect(
        clippy::float_cmp,
        clippy::inline_always,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "exact opacity gate and nonnegative u16 flag bitmask on the per-instance hot path"
    )]
    #[inline(always)]
    fn record_instance_kind(&mut self, inst: &Instance) {
        debug_assert!(!self.frame.compact_glyphs.is_active());
        if let Some(open) = &mut self.frame.open {
            let kind = inst.meta[0];
            if kind >= KIND_CONVEX {
                open.has_analytic_path = true;
                if kind == KIND_POLYLINE {
                    // Non-opaque or stub polylines use `polyline_coverage` in
                    // `fs_full` so `fs_partial_analytic` stays register-light.
                    open.maybe_coverage = false;
                } else {
                    let flags = inst.uv[1] as u32;
                    if inst.uv[0] > 4.0 && (flags & 1024) != 0 {
                        open.vertex_flags |= PASS_OUTSET_HULL;
                    }
                    if inst.uv[0] > 4.0 && (flags & 1) != 0 {
                        open.vertex_flags |= PASS_OPAQUE_POLYGON;
                    }
                }
            } else if kind == KIND_FILL {
                if (open.vertex_flags & PASS_GENERAL_SHAPE) == 0
                    && ((inst.shape.radii[0].to_bits()
                        | inst.shape.radii[1].to_bits()
                        | inst.shape.radii[2].to_bits()
                        | inst.shape.radii[3].to_bits()
                        | inst.affine[1].to_bits()
                        | inst.affine[2].to_bits())
                        & 0x7fff_ffff)
                        != 0
                {
                    open.vertex_flags |= PASS_GENERAL_SHAPE;
                }
                if inst.shape.exponent == 2.0 && inst.shape.radii == [inst.shape.half[0]; 4] {
                    open.vertex_flags |= PASS_OUTSET_HULL | PASS_OPAQUE_POLYGON;
                } else if (open.vertex_flags & PASS_OPAQUE_POLYGON) == 0
                    && inst.meta[1] == PAINT_SOLID
                    && inst.color[3] * inst.params[1] == 1.0
                    && ((inst.shape.radii[0].to_bits()
                        | inst.shape.radii[1].to_bits()
                        | inst.shape.radii[2].to_bits()
                        | inst.shape.radii[3].to_bits())
                        & 0x7fff_ffff)
                        != 0
                {
                    open.vertex_flags |= PASS_OPAQUE_POLYGON;
                }
            }
            Self::accumulate_opaque(open, inst, kind);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_tier_promotion(&mut self, inst: &Instance, tier: u32) {
        self.frame.tier_scratch.push(TierPromotion {
            src_index: instance_index(self.frame.instances.len()),
            tier,
            orig_meta3: inst.meta[3],
            affine: inst.affine,
            bounds: inst.bounds,
            shape: inst.shape,
            color: inst.color,
            params: inst.params,
        });
    }

    /// Emits `inst` into the current draw range, segmenting on its
    /// specialised fragment variant. Under a pending clip mask the
    /// instance's `uv.zw` is patched after the mask is stored.
    #[expect(
        clippy::float_cmp,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "exact unit-opacity test and nonnegative u16 flag bitmask"
    )]
    fn push_instance(&mut self, inst: &Instance) {
        debug_assert!(!self.frame.compact_glyphs.is_active());
        self.set_variant(inst);
        if let Some(open) = &mut self.frame.open {
            let kind = inst.meta[0];
            if kind >= KIND_CONVEX {
                open.has_analytic_path = true;
                if kind == KIND_POLYLINE {
                    open.maybe_coverage = false;
                } else {
                    let flags = inst.uv[1] as u32;
                    if inst.uv[0] > 4.0 && (flags & 1024) != 0 {
                        open.vertex_flags |= PASS_OUTSET_HULL;
                    }
                    if inst.uv[0] > 4.0 && (flags & 1) != 0 {
                        open.vertex_flags |= PASS_OPAQUE_POLYGON;
                    }
                }
            } else if kind == KIND_FILL
                && (open.vertex_flags & PASS_GENERAL_SHAPE) == 0
                && ((inst.shape.radii[0].to_bits()
                    | inst.shape.radii[1].to_bits()
                    | inst.shape.radii[2].to_bits()
                    | inst.shape.radii[3].to_bits()
                    | inst.affine[1].to_bits()
                    | inst.affine[2].to_bits())
                    & 0x7fff_ffff)
                    != 0
            {
                open.vertex_flags |= PASS_GENERAL_SHAPE;
            }
            if open.maybe_coverage {
                Self::accumulate_opaque(open, inst, kind);
                if kind == KIND_FILL {
                    if inst.shape.exponent == 2.0 && inst.shape.radii == [inst.shape.half[0]; 4] {
                        open.vertex_flags |= PASS_OUTSET_HULL | PASS_OPAQUE_POLYGON;
                    } else if (open.vertex_flags & PASS_OPAQUE_POLYGON) == 0
                        && inst.meta[1] == PAINT_SOLID
                        && inst.color[3] * inst.params[1] == 1.0
                        && ((inst.shape.radii[0].to_bits()
                            | inst.shape.radii[1].to_bits()
                            | inst.shape.radii[2].to_bits()
                            | inst.shape.radii[3].to_bits())
                            & 0x7fff_ffff)
                            != 0
                    {
                        open.vertex_flags |= PASS_OPAQUE_POLYGON;
                    }
                    let tier = interior_tier(inst);
                    if tier != 0 {
                        self.push_tier_promotion(inst, tier);
                    }
                }
            }
        }
        if self.frame.instances.is_capturing_first() {
            let sig = (inst.meta[3] & (FLAG_HAS_CLIP << 24) == 0)
                .then(|| super::damage::instance_signature(inst, &self.frame.stops));
            self.frame
                .instances
                .record_first_sig_if_armed(sig, inst.meta[0]);
        }
        self.frame.instances.push_ref(inst);
        if let Some(pending) = self.mask_pending {
            self.mask_patches
                .push((instance_index(self.frame.instances.len() - 1), pending));
        }
    }

    /// Renders `body` into an isolated scratch texture, composited back at
    /// `opacity` under the saved outer clip.
    ///
    /// When the isolation exists only for `opacity < 1`, first runs `body`
    /// non-isolated: if it stays in the current pass and its instances'
    /// device bboxes are pairwise disjoint, the instances cannot overlap
    /// and folding `opacity` into each is identical to the isolated
    /// composite. An unclipped overlapping batch can become the scratch pass
    /// directly; nested or clipped batches are rolled back and isolated again.
    #[expect(
        clippy::too_many_arguments,
        reason = "an isolate carries the clip, style and pixel-space state of one scope"
    )]
    fn isolate(
        &mut self,
        inner_clip: Option<DeviceClip>,
        filter: Option<LayerFilter>,
        opacity: f32,
        blend: cherenkov::BlendMode,
        space: cherenkov::BlendSpace,
        mut body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        if filter.is_none()
            && opacity < 1.0
            && blend == cherenkov::BlendMode::Normal
            && space == self.current_space()
            && self.try_passthrough(opacity, inner_clip.is_none(), &mut body, glyphs)?
        {
            return Ok(());
        }
        self.isolate_direct(inner_clip, filter, opacity, blend, space, body, glyphs)
    }

    /// [`isolate`](Self::isolate) without the pass-through speculation:
    /// for a body that can never fold into the parent pass — the member
    /// scope of a filtered member always opens its nested filter scope.
    #[expect(
        clippy::too_many_arguments,
        reason = "an isolate carries the clip, style and pixel-space state of one scope"
    )]
    // Keep the recursive body call off the ordinary drawing walk's
    // stack; the scope's saved state lives on `isolations`.
    #[inline(never)]
    fn isolate_direct(
        &mut self,
        inner_clip: Option<DeviceClip>,
        filter: Option<LayerFilter>,
        opacity: f32,
        blend: cherenkov::BlendMode,
        space: cherenkov::BlendSpace,
        mut body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        self.open_isolation(inner_clip, filter, opacity, blend, space);
        body(self, glyphs)?;
        self.close_isolation();
        Ok(())
    }

    /// Opens an isolation scope: `body` draws into the scratch at the new
    /// depth, and [`close_isolation`](Self::close_isolation) composites it
    /// back at `opacity` under the saved outer clip.
    fn open_isolation(
        &mut self,
        inner_clip: Option<DeviceClip>,
        filter: Option<LayerFilter>,
        opacity: f32,
        blend: cherenkov::BlendMode,
        space: cherenkov::BlendSpace,
    ) {
        self.depth += 1;
        let scratch = self.depth - 1;
        let (outer_clip, outer_member_clip) = (self.clip, self.member_outer_clip.take());
        self.set_clip(inner_clip);
        // A member's union sample inside this scratch carries no
        // ancestor clip — the composite applies them itself.
        // Nested isolations split this scratch's open pass into segments;
        // every segment at this depth needs the region.
        let passes_start = self.frame.passes.len();
        // Backdrop captures inside the body sample the nearest *semantic*
        // isolation's target; the scratches opened since it — pass-through
        // and translucent levels alike — compose over the capture at full
        // opacity, so a member under a fading ancestor sees what lies
        // behind it. Blend, space and filter isolations change what the
        // member sees; translucent and pass-through ones do not.
        let semantic = filter.is_some()
            || blend != cherenkov::BlendMode::Normal
            || space != self.current_space();
        // Members composite in the level's resolved space: the declared
        // one, or the space it merges back into for a level declaring
        // none — the caller resolves it, so a pass-through level shares
        // the enclosing space.
        let storage = space;
        if self.scratch_space.len() <= scratch {
            self.scratch_space
                .resize(scratch + 1, cherenkov::BlendSpace::Linear);
        }
        self.scratch_space[scratch] = storage;
        self.begin_pass(Target::Scratch(scratch), Some([0.0; 4]));
        let inst_start = self.frame.instances.len();
        let filters_start = self.frame.filter_scopes.len();
        let saved_capture = self.capture_isolation;
        let saved_target = self.semantic_target;
        let saved_scratches = take(&mut self.looked_through_scratches);
        self.capture_isolation = false;
        if semantic {
            self.semantic_target = Target::Scratch(scratch);
        } else {
            self.looked_through_scratches.clone_from(&saved_scratches);
            self.looked_through_scratches.push((scratch, passes_start));
        }
        self.space_stack.push(storage);
        self.isolations.push(Isolation {
            inner_clip,
            filter,
            opacity,
            blend,
            space,
            scratch,
            storage,
            outer_clip,
            outer_member_clip,
            passes_start,
            inst_start,
            filters_start,
            saved_capture,
            saved_target,
            saved_scratches,
        });
        if let Some(open) = &mut self.frame.open {
            if self.local.is_none()
                && self.depth == self.isolations.len()
                && self.isolations.iter().all(|iso| iso.filter.is_none())
            {
                open.vertex_flags |= OPEN_CULLABLE;
            } else {
                open.vertex_flags &= !OPEN_CULLABLE;
            }
        }
    }

    /// Closes the innermost open isolation: finishes its scratch segment,
    /// sizes it to the drawn content, and emits the composite into the
    /// enclosing target under the saved outer clip. Returns the scope's
    /// record so a part boundary can reopen it
    /// ([`Lowering::next_part`]).
    fn close_isolation(&mut self) -> Isolation {
        let mut entry = self
            .isolations
            .pop()
            .expect("close_isolation requires an open isolation");
        let scratch = entry.scratch;
        debug_assert_eq!(scratch, self.depth - 1, "scopes close in LIFO order");
        self.space_stack.pop();
        self.finish_pass();
        self.depth -= 1;
        self.set_clip(entry.outer_clip);
        self.member_outer_clip = entry.outer_member_clip;
        let inner_capture = self.capture_isolation;
        self.capture_isolation |= entry.saved_capture;
        self.semantic_target = entry.saved_target;
        self.looked_through_scratches = std::mem::take(&mut entry.saved_scratches);
        let outer_target = self.current_target();
        let has_descendant_filters = self.frame.filter_scopes.len() > entry.filters_start;
        let destructive = entry.blend.is_destructive();
        let bounds = self.isolation_scope_bounds(&entry, inner_capture, destructive);
        let last_pass = self.frame.passes.len() - 1;
        let filter_pass = entry.filter.map(|_| last_pass);
        let filter_key = entry.filter.map(|f| FilterKey::Layer(f.id.raw()));
        let region = self.isolation_region(filter_key, bounds, &entry);
        if region[2] == 0 || region[3] == 0 {
            debug_assert!(!inner_capture);
            for i in (entry.passes_start..self.frame.passes.len()).rev() {
                if self.frame.passes[i].target == Target::Scratch(scratch) {
                    self.frame.remove_pass(i);
                }
            }
            self.begin_pass(outer_target, None);
            return entry;
        }
        for pass in &mut self.frame.passes[entry.passes_start..] {
            if pass.target == Target::Scratch(scratch) {
                pass.region = region;
            }
        }
        self.begin_pass(outer_target, None);
        let needs_backdrop_copy =
            entry.blend != BlendMode::Normal || entry.storage != self.current_space();
        let composite_pass = self.frame.passes.len();
        let prior_backdrop_copy = needs_backdrop_copy
            .then(|| {
                let open = self.frame.open.as_mut();
                let prev = open.as_ref().and_then(|o| o.backdrop_copy);
                if let Some(o) = open {
                    o.backdrop_copy = Some(region);
                }
                prev
            })
            .flatten();
        if destructive {
            self.set_clip(entry.inner_clip.or(entry.outer_clip));
        }
        let composite_inst = self.frame.instances.len();
        #[expect(clippy::cast_precision_loss, reason = "region fits the surface")]
        let origin = [region[0] as f32, region[1] as f32];
        self.emit_composite(
            Source::Scratch(scratch),
            origin,
            entry.opacity,
            region,
            entry.blend,
            entry.storage,
        );
        if destructive {
            self.set_clip(entry.outer_clip);
        }
        if filter_key.is_some() || has_descendant_filters {
            self.push_filter_scope(
                scratch,
                entry.passes_start,
                last_pass,
                filter_pass,
                filter_key,
                composite_pass,
                composite_inst,
                bounds,
                FilterScopeComposite::Texture,
                needs_backdrop_copy,
                prior_backdrop_copy,
            );
        }
        entry
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface size is a small positive float"
    )]
    fn isolation_scope_bounds(
        &self,
        entry: &Isolation,
        inner_capture: bool,
        destructive: bool,
    ) -> FilterScopeBounds {
        if inner_capture {
            FilterScopeBounds::FullSurface
        } else if destructive {
            FilterScopeBounds::Destructive(clip_region(
                entry.inner_clip.or(entry.outer_clip),
                self.width as u32,
                self.height as u32,
            ))
        } else {
            FilterScopeBounds::Tight
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface size is a small positive float"
    )]
    fn isolation_region(
        &mut self,
        filter_key: Option<FilterKey>,
        bounds: FilterScopeBounds,
        entry: &Isolation,
    ) -> [u32; 4] {
        let last_pass = self.frame.passes.len() - 1;
        if let Some(key) = filter_key {
            self.frame.filters.push((last_pass, key));
            if let Some(transform) = entry.filter.and_then(|filter| filter.transform) {
                self.frame.filter_transforms.push((last_pass, transform));
            }
            return [0, 0, self.width as u32, self.height as u32];
        }
        match bounds {
            FilterScopeBounds::FullSurface => [0, 0, self.width as u32, self.height as u32],
            FilterScopeBounds::Destructive(clip) => clip,
            FilterScopeBounds::Tight => tight_region(
                &self.frame.instances[entry.inst_start..],
                self.width as u32,
                self.height as u32,
            ),
        }
    }

    /// Capture a silhouette in padded device coordinates, convolve it, then
    /// apply the outer clip. Padding retains off-surface contributors.
    #[inline(never)]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "finite nonnegative capture extents checked before conversion"
    )]
    fn silhouette_scope(
        &mut self,
        parameters: super::shadow::Parameters,
        mut body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        if !parameters.spread.is_finite() {
            return Err(RenderError::Render("non-finite shadow parameters".into()));
        }
        let sigma = parameters.sigma;
        let transform = self.transform * parameters.transform;
        if !transform.is_finite() || !transform.inverse().is_finite() {
            return Err(RenderError::Render("invalid silhouette transform".into()));
        }
        let (px, py) =
            cherenkov::lowering::shadow::capture_padding(transform, sigma, parameters.spread);
        let width = 2.0f64.mul_add(px, f64::from(self.width));
        let height = 2.0f64.mul_add(py, f64::from(self.height));
        if !width.is_finite()
            || !height.is_finite()
            || width > f64::from(u32::MAX)
            || height > f64::from(u32::MAX)
        {
            return Err(RenderError::Render(
                "shadow capture exceeds addressable extent".into(),
            ));
        }
        // The silhouette is a scratch too: clips in force at its open
        // apply when its shadow composites, so the body's member outer
        // clip is `None` for the same reason `isolate_direct`'s is.
        let saved = (self.transform, self.width, self.height, self.clip);
        let saved_member_outer = self.member_outer_clip.take();
        self.finish_pass();
        let passes_start = self.frame.passes.len();
        self.depth += 1;
        let scratch = self.depth - 1;
        self.transform = Affine::translate((px, py)) * self.transform;
        self.width = width as f32;
        self.height = height as f32;
        self.clip = None;
        // The silhouette stores the enclosing level's space — it is
        // member content, not an isolation.
        if self.scratch_space.len() <= scratch {
            self.scratch_space
                .resize(scratch + 1, cherenkov::BlendSpace::Linear);
        }
        self.scratch_space[scratch] = self.current_space();
        self.begin_pass(Target::Scratch(scratch), Some([0.0; 4]));
        body(self, glyphs)?;
        self.finish_pass();
        let pass = self.frame.passes.len() - 1;
        self.frame.passes[pass].region = [0, 0, width as u32, height as u32];
        let region = shadow_region(self.frame, pass, [px as u32, py as u32]);
        (self.transform, self.width, self.height, self.clip) = saved;
        self.member_outer_clip = saved_member_outer;
        self.depth -= 1;
        if region[2] == 0 || region[3] == 0 {
            for i in (passes_start..self.frame.passes.len()).rev() {
                if self.frame.passes[i].target == Target::Scratch(scratch) {
                    self.frame.remove_pass(i);
                }
            }
            self.begin_pass(self.current_target(), None);
            return Ok(());
        }
        for pass in &mut self.frame.passes[passes_start..] {
            if pass.target == Target::Scratch(scratch) {
                pass.region = region;
            }
        }
        self.frame.shadows.push((
            pass,
            super::shadow::Parameters {
                transform,
                ..parameters
            },
        ));
        self.begin_pass(self.current_target(), None);
        let mut instance = self.base(KIND_SPAN, affine(Affine::IDENTITY), self.clip);
        let origin = [region[0] as f32 - px as f32, region[1] as f32 - py as f32];
        instance.bounds = [
            origin[0].max(0.0),
            origin[1].max(0.0),
            (origin[0] + region[2] as f32).min(self.width),
            (origin[1] + region[3] as f32).min(self.height),
        ];
        instance.meta[1] = PAINT_TEXTURE;
        let grad_stop = push_grad_stop(
            &mut self.frame.stops,
            [origin[0], origin[1], 0.0, 0.0],
            [0.0; 4],
        );
        instance.set_grad_stop(grad_stop);
        if self.scratch_space[scratch] == cherenkov::BlendSpace::SrgbEncoded {
            instance.meta[3] |= FLAG_TEX_SRGB << 24;
        }
        self.set_source(Some(Source::Scratch(scratch)));
        self.push_instance(&instance);
        self.set_source(None);
        Ok(())
    }

    /// Speculative pass-through for [`Lowering::isolate`]. Returns `Ok(true)`
    /// when `body` stayed in one pass (folding opacity for disjoint bounds,
    /// or promoting an unclipped overlapping batch into a scratch pass).
    /// Otherwise rolls back and returns `Ok(false)` for nested/clipped isolation.
    // Keep the speculative snapshot, live across the recursive body, off
    // the ordinary drawing walk's stack.
    #[inline(never)]
    fn try_passthrough(
        &mut self,
        opacity: f32,
        inner_unclipped: bool,
        body: &mut impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<bool, RenderError> {
        if self.frame.compact_glyphs.is_active() {
            self.frame.materialize_compact_glyphs();
        }
        let snap = self.frame.snapshot();
        let patches = (self.cell_patches.len(), self.mask_patches.len());
        let depth = self.depth;
        let clip = self.clip;
        let transform = self.transform;
        let capture = self.capture_isolation;
        let draws = self.projective_draws;
        let part = self.part;
        // This batch can become a scratch image even while drawing into
        // an output part. Classify the batch independently of its parent.
        if let Some(open) = &mut self.frame.open {
            open.color_range = super::present::ColorRange::Standard;
        }
        // A speculative pass may roll back its local render passes. Only
        // the final surface walk may retain picture pixels.
        let pictures = self.pictures.take();
        let result = body(self, glyphs);
        self.pictures = pictures;
        // The speculated level is translucent, and eligibility keeps every
        // ancestor of a promoted layer opaque: its body never crosses a
        // part boundary.
        assert!(
            self.part == part,
            "a promoted layer must composite at the surface level"
        );
        // A projective composite never takes the pass-through: the layer
        // above it isolates for real.
        let folds = result.is_ok() && self.projective_draws == draws;
        let new = &self.frame.instances[snap.instances..];
        if folds && self.frame.passes.len() == snap.passes && bboxes_disjoint(new) {
            if let (Some(open), Some(parent)) = (&mut self.frame.open, &snap.open) {
                open.color_range = open.color_range.max(parent.color_range);
            }
            for inst in &mut self.frame.instances[snap.instances..] {
                inst.params[1] *= opacity;
            }
            return Ok(true);
        }
        if folds
            && inner_unclipped
            && clip.is_none()
            && self.frame.passes.len() == snap.passes
            && self.frame.open.is_some()
        {
            self.promote_isolation(snap, opacity);
            return Ok(true);
        }
        self.frame.restore(snap);
        self.clip_stop = None;
        self.cell_patches.truncate(patches.0);
        self.mask_patches.truncate(patches.1);
        self.depth = depth;
        self.set_clip(clip);
        self.transform = transform;
        self.capture_isolation = capture;
        self.projective_draws = draws;
        result?;
        Ok(false)
    }

    /// Reuse an overlapping speculative batch as the isolated pass. The body
    /// stayed in one pass and used the same (empty) inner and outer clip, so
    /// its instances, stops and pending atlas patches already are final.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface dimensions and instance indices fit u32"
    )]
    fn promote_isolation(&mut self, snap: FrameSnapshot, opacity: f32) {
        self.end_segment();
        let mut open = self
            .frame
            .open
            .take()
            .expect("speculation has an open pass");
        let first = snap.instances as u32;
        open.ranges.retain_mut(|range| {
            range.instances.start = range.instances.start.max(first);
            range.instances.start < range.instances.end
        });
        let outer_target = open.target;
        self.frame.open = snap.open;
        self.finish_pass_at(snap.instances);
        let region = tight_region(
            &self.frame.instances[snap.instances..],
            self.width as u32,
            self.height as u32,
        );
        if region[2] != 0 && region[3] != 0 {
            if open.has_analytic_path {
                for range in &mut open.ranges {
                    if range.variant == ShaderVariant::Simple {
                        range.variant = ShaderVariant::Full;
                    }
                }
            }
            // The promoted pass stores the parent's space: the batch's
            // members drew as if into the enclosing level.
            if self.scratch_space.len() <= self.depth {
                self.scratch_space
                    .resize(self.depth + 1, cherenkov::BlendSpace::Linear);
            }
            self.scratch_space[self.depth] = open.space;
            self.frame.passes.push(Pass {
                color_range: open.color_range,
                target: Target::Scratch(self.depth),
                clear: Some([0.0; 4]),
                ranges: open.ranges,
                region,
                space: open.space,
                backdrop_copy: None,
                capture: None,
                tier_ranges: [Range::default(), Range::default()],
                has_opaque_interior: open.has_opaque_interior,
                has_analytic_path: open.has_analytic_path,
                vertex_flags: open.vertex_flags,
                hoisted_waves: Vec::new(),
            });
        }
        self.begin_pass(outer_target, None);
        if region[2] != 0 && region[3] != 0 {
            #[expect(clippy::cast_precision_loss, reason = "region fits the surface")]
            let origin = [region[0] as f32, region[1] as f32];
            self.emit_composite(
                Source::Scratch(self.depth),
                origin,
                opacity,
                region,
                cherenkov::BlendMode::Normal,
                open.space,
            );
        }
    }

    /// Emits the group's capture passes — one per region: `region` is
    /// copied from `copy_from`, the semantic target at the first member's
    /// paint-order position for an unanchored group or at the anchor's
    /// position for an anchored one. Every looked-through scratch opened
    /// since the semantic target that holds draws by then composes over
    /// the copy. A reduced-scale group composes over the device pixels
    /// under the region and resolves them onto the capture grid.
    fn emit_capture(&mut self, gid: u64, copy_from: Target) {
        // A group no drawn member samples is not captured.
        if !self.anchor_scratch.hidden.captures(gid) {
            return;
        }
        let plan = &self.backdrops[&gid];
        let regions = plan.regions.clone();
        if regions.is_empty() {
            return;
        }
        let scale = plan.spec.scale();
        let levels = plan.spec.levels().get();
        let space = plan.spec.member_blend_space();
        let current = self.current_target();
        // The capture pass draws in the semantic target's space — the
        // surface's storage space at the root — and every looked-through
        // scratch shares it: a level in another space is semantic, so
        // each composites over the copy source-over at full opacity. The
        // capture itself stores the group's working space: a capture in
        // another space resolves into it, at any scale.
        let copy_space = self.target_space(copy_from);
        self.capture_space.insert(gid, copy_space);
        // Only a looked-through level that painted something before the
        // capture composites over the copy. Whether it did is the
        // lowering's own record: the scratch's passes since its level
        // opened carry the instances emitted into them. An empty
        // ancestor adds no composite — a reduced capture under it
        // resolves straight from `copy_from`, unstaged. The open pass
        // holds what the innermost level painted before the member; the
        // member has not drawn yet. Close it into `frame.passes` first.
        self.finish_pass();
        self.painted_scratches.clear();
        self.painted_scratches
            .extend(
                self.looked_through_scratches
                    .iter()
                    .filter_map(|&(s, start)| {
                        self.frame.passes[start..]
                            .iter()
                            .any(|pass| {
                                pass.target == Target::Scratch(s) && !pass.ranges.is_empty()
                            })
                            .then_some(s)
                    }),
            );
        for (r, region) in regions.iter().enumerate() {
            #[expect(clippy::cast_possible_truncation, reason = "regions fit u32")]
            let r = r as u32;
            self.begin_pass(
                Target::Backdrop {
                    group: gid,
                    region: r,
                },
                None,
            );
            let resolve = (!scale.is_full() || space != copy_space)
                .then(|| self.resolve(*region, scale, space));
            if let Some(open) = &mut self.frame.open {
                open.capture = Some(Capture {
                    group: gid,
                    region: r,
                    copy_from,
                    resolve,
                    levels,
                });
            }
            let covered = resolve.map_or(*region, |resolve| resolve.device);
            for i in 0..self.painted_scratches.len() {
                let k = self.painted_scratches[i];
                // Looked-through scratches cover the full surface (see
                // `isolate`), so their texel origin is (0, 0), and each
                // is stored in the copy's space.
                self.emit_composite(
                    Source::Scratch(k),
                    [0.0, 0.0],
                    1.0,
                    covered,
                    cherenkov::BlendMode::Normal,
                    self.target_space(copy_from),
                );
            }
            self.finish_pass();
            let pass = self.frame.passes.len() - 1;
            if let Some(key) = self.backdrop_filters.get(&gid) {
                self.frame.filters.push((pass, *key));
            }
        }
        self.begin_pass(current, None);
        self.capture_isolation = true;
    }

    /// The resolve of capture-grid `region` at `scale` into `space`: the
    /// device rect its texels cover, one pixel wider on each side so the
    /// shader's f32 spans never reach past it, clipped to this walk's
    /// raster.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the region lies on the grid of this walk's raster, which is a small positive size"
    )]
    fn resolve(
        &self,
        region: [u32; 4],
        scale: cherenkov::CaptureScale,
        space: cherenkov::BlendSpace,
    ) -> Resolve {
        let (w, h) = (self.width as u32, self.height as u32);
        let s = f64::from(scale.get());
        let x0 = ((f64::from(region[0]) / s).floor() as u32).saturating_sub(1);
        let y0 = ((f64::from(region[1]) / s).floor() as u32).saturating_sub(1);
        let x1 = ((f64::from(region[0] + region[2]) / s).ceil() as u32 + 1).min(w);
        let y1 = ((f64::from(region[1] + region[3]) / s).ceil() as u32 + 1).min(h);
        Resolve {
            scale: scale.get(),
            space,
            device: [x0, y0, x1 - x0, y1 - y0],
            extent: [w, h],
        }
    }

    /// Whether `member` draws against group `gid`'s union field: its
    /// sample's instance clip carries `member_outer_clip` — the clip in
    /// force outside the member's own clip scope — so a non-destructive
    /// member may emit it outside the member clip scope.
    fn union_member(&self, gid: u64, member: LayerId) -> bool {
        self.backdrops
            .get(&gid)
            .and_then(|plan| plan.members.get(&member))
            .is_some_and(|entry| entry.union.is_some())
    }

    /// Emits a member's composite of the shared capture as the
    /// bottom-most draw inside its clip, covering `member ∩ region`,
    /// at full strength — the member's own scope attenuates it at
    /// composite. Members without an effect on a 1:1 capture keep the
    /// plain `PAINT_TEXTURE` sample; an effect, or a reduced-scale
    /// capture, turns the instance into `PAINT_BACKDROP` with its kind
    /// and parameter stops packed in `meta[3]`'s low bits.
    #[expect(clippy::cast_precision_loss, reason = "region fits the surface")]
    fn emit_backdrop_sample(
        &mut self,
        sample: &cherenkov::BackdropSample,
        member: LayerId,
    ) -> Result<(), RenderError> {
        let gid = sample.group().raw();
        let effect = sample.effect();
        let Some(plan) = self.backdrops.get(&gid) else {
            return Ok(());
        };
        let Some(&entry) = plan.members.get(&member) else {
            return Ok(());
        };
        let Some(&region) = plan.regions.get(entry.region as usize) else {
            return Ok(());
        };
        if region[2] == 0 || region[3] == 0 {
            return Ok(());
        }
        let spec = plan.spec;
        let scale = spec.scale();
        let s = f64::from(scale.get());
        let (rx, ry, rw, rh) = (
            region[0] as f32,
            region[1] as f32,
            region[2] as f32,
            region[3] as f32,
        );
        // The device rect the region's texels cover.
        let bounds = entry.draw.intersect(Rect::new(
            f64::from(region[0]) / s,
            f64::from(region[1]) / s,
            f64::from(region[0] + region[2]) / s,
            f64::from(region[1] + region[3]) / s,
        ));
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return Ok(());
        }
        let mut inst = if entry.union.is_some() {
            // A union-field member's instance clip carries the clip in
            // force outside the member's own clip scope: the member's
            // own clip is in its union record, and the ownership-weighted
            // field replaces its coverage term. The scope tracks it — a
            // value captured earlier could name a mask `mask_pending`
            // no longer holds.
            self.base(KIND_SPAN, affine(Affine::IDENTITY), self.member_outer_clip)
        } else {
            self.base(KIND_SPAN, affine(Affine::IDENTITY), self.clip)
        };
        inst.bounds = [
            f32_f64(bounds.x0),
            f32_f64(bounds.y0),
            f32_f64(bounds.x1),
            f32_f64(bounds.y1),
        ];
        inst.meta[1] = PAINT_TEXTURE;
        inst.params[1] = 1.0;
        // `grad.xy` carries the capture region's texel origin.
        let mut grad = [rx, ry, 0.0, 0.0];
        let mut grad2 = [0.0; 4];
        // A member blending in a space unlike the pass's storage reads
        // the canvas from a copy of its draw rect and writes the result
        // unblended.
        let explicit = spec.member_blend_space() != self.current_space();
        let mut pipeline = PipelineKind::SrcOver;
        if effect.is_some() || !scale.is_full() || entry.union.is_some() || explicit {
            inst.meta[1] = super::instance::PAINT_BACKDROP;
            // `grad.z` maps device points onto the capture grid.
            grad[2] = scale.get();
            // `grad.w` is the group's level count for `backdrop_sample_level`.
            grad[3] = spec.levels().get() as f32;
            // `color.x` is the member's recording scale, `px.scale`.
            inst.color[0] = sample.recording_scale().get();
            // The span's bounds are device space, so its affine is free:
            // it carries the member layer's transform, `px.local`'s
            // inverse (preserving clip_stop/grad_stop in affine[6..8]).
            inst.set_affine_coeffs(affine(entry.transform));
            // `grad2.xy` is the region's size in texels; `grad2.zw` the
            // member's device size for effect shaders: the unclipped
            // bounds, not the visible intersection.
            grad2 = [
                rw,
                rh,
                f32_f64(entry.bounds.width()),
                f32_f64(entry.bounds.height()),
            ];
            if effect.is_none() {
                // A reduced capture is a bilinear sample at `p · s`, never
                // a texel read at `p`.
                inst.meta[3] |= super::instance::EFFECT_SAMPLE;
            }
        }
        let grad_stop = push_grad_stop(&mut self.frame.stops, grad, grad2);
        inst.set_grad_stop(grad_stop);
        if let Some(base) = entry.union {
            // `uv.xy` bitcast carries the record run's base and the
            // member's index; `params.x` the member's outer extent.
            inst.meta[3] |= FLAG_UNION << 24;
            inst.uv[0] = f32::from_bits(base);
            inst.uv[1] = f32::from_bits(entry.ord);
            inst.params[0] = entry.outer;
        }
        if let Some(effect) = effect
            && let Some(effect_pipeline) =
                self.pack_member_effect(&mut inst, effect, entry.union.is_some(), explicit)?
        {
            pipeline = effect_pipeline;
        }
        // The capture stores the group's working space; every read of it
        // interpolates there and returns the linear working space.
        if spec.member_blend_space() == cherenkov::BlendSpace::SrgbEncoded {
            inst.meta[3] |= FLAG_TEX_SRGB << 24;
        }
        if explicit {
            self.open_member_blend_pass(&mut inst, &mut pipeline);
        }
        self.set_source(Some(Source::Backdrop {
            group: gid,
            region: entry.region,
        }));
        self.set_pipeline(pipeline);
        self.push_instance(&inst);
        self.set_pipeline(PipelineKind::SrcOver);
        self.set_source(None);
        Ok(())
    }

    /// Packs a member's backdrop effect into `inst`: its parameter stops
    /// go to the frame's stop buffer, `meta[2]` names the first and
    /// `meta[3]` carries the kind and count. A shader effect returns the
    /// pipeline that runs it, replacing the canvas when the member blends
    /// in an explicit space.
    fn pack_member_effect(
        &mut self,
        inst: &mut Instance,
        effect: &cherenkov::BackdropEffect,
        union_field: bool,
        explicit: bool,
    ) -> Result<Option<PipelineKind>, RenderError> {
        // Refraction and shader effects evaluate the member clip's SDF; a
        // path/mask clip has no analytic shape to read. A union-field
        // member reads its own clip from its record, so a mask on the
        // *ancestors'* merged clip stays legal.
        if !matches!(effect, cherenkov::BackdropEffect::Color(_))
            && !union_field
            && self.clip.is_none_or(|c| c.mask.is_some())
        {
            return Err(RenderError::Unsupported(names::BACKDROP_EFFECT_SDF_PATH));
        }
        #[expect(clippy::cast_possible_truncation, reason = "stop counts fit u32")]
        let first = self.frame.stops.len() as u32;
        let (kind, count) = push_effect_stops(&mut self.frame.stops, effect);
        inst.meta[2] = first;
        inst.meta[3] |= kind | (count << 8);
        Ok(match effect {
            cherenkov::BackdropEffect::Shader(s) => Some(PipelineKind::Effect {
                id: s.shader.raw(),
                replace: explicit,
            }),
            _ => None,
        })
    }

    /// Opens the pass a member blending in a space unlike the pass's
    /// storage composites in: its backdrop copy covers the instance,
    /// `color.yz` carries the copy's device origin, and `FLAG_BLEND_SRC`
    /// marks the member's space. The result is written unblended, so a
    /// source-over composite becomes `Replace`.
    #[expect(clippy::cast_precision_loss, reason = "region fits the surface")]
    fn open_member_blend_pass(&mut self, inst: &mut Instance, pipeline: &mut PipelineKind) {
        let copy = covering_region(inst.bounds, self.width, self.height);
        self.begin_pass(self.current_target(), None);
        if let Some(open) = &mut self.frame.open {
            open.backdrop_copy = Some(copy);
        }
        inst.color[1] = copy[0] as f32;
        inst.color[2] = copy[1] as f32;
        inst.meta[3] |= FLAG_BLEND_SRC << 24;
        if *pipeline == PipelineKind::SrcOver {
            *pipeline = PipelineKind::Replace;
        }
    }

    /// Emits the composite quad sampling `source` at texel origin
    /// `origin` onto the current target, covering `region`
    /// (`x, y, w, h` device pixels). `src_space` is the space the source
    /// texture stores; the composite blends in it, so a source stored
    /// unlike the current target forces the explicit-composite pipeline
    /// even under `Normal`.
    fn emit_composite(
        &mut self,
        source: Source,
        origin: [f32; 2],
        opacity: f32,
        region: [u32; 4],
        blend: cherenkov::BlendMode,
        src_space: cherenkov::BlendSpace,
    ) {
        #[expect(clippy::cast_precision_loss, reason = "region fits the surface")]
        let (rx, ry, rw, rh) = (
            region[0] as f32,
            region[1] as f32,
            region[2] as f32,
            region[3] as f32,
        );
        // `KIND_SPAN` coverage is exactly 1: the region edge is the
        // content's edge, not a shape boundary the SDF would antialias
        // into a half-covered rim — wrong under a non-Normal blend.
        // Bounds are device-space for spans and the texture paint reads
        // `pixel`, so the affine is irrelevant.
        let mut inst = self.base(KIND_SPAN, affine(Affine::IDENTITY), self.clip);
        inst.bounds = [rx, ry, rx + rw, ry + rh];
        inst.meta[1] = PAINT_TEXTURE;
        inst.params[1] = opacity;
        // `grad.xy` carries the sampled texture's texel origin.
        let grad_stop = push_grad_stop(
            &mut self.frame.stops,
            [origin[0], origin[1], 0.0, 0.0],
            [0.0; 4],
        );
        inst.set_grad_stop(grad_stop);
        if src_space == cherenkov::BlendSpace::SrgbEncoded {
            inst.meta[3] |= FLAG_TEX_SRGB << 24;
        }
        // The composite blends in the source level's space; a mismatch
        // with the pass's storage needs the explicit-composite pipeline
        // (the destination converts in and the result back).
        let dst_space = self
            .frame
            .open
            .as_ref()
            .map_or_else(|| self.current_space(), |open| open.space);
        let cross = src_space != dst_space;
        if cross {
            inst.meta[3] |= FLAG_BLEND_SRC << 24;
        }
        let code = blend_code(blend);
        if code != 0 || cross {
            inst.meta[3] |= code << BLEND_CODE_SHIFT;
            self.set_pipeline(PipelineKind::Replace);
        }
        self.set_source(Some(source));
        self.push_instance(&inst);
        self.set_source(None);
        if code != 0 || cross {
            self.set_pipeline(PipelineKind::SrcOver);
        }
    }

    /// An instance of `kind` under the current transform and clip.
    /// A bare instance in `kind` with `clip` applied — callers that do
    /// not pass `self.clip` override the clip state, like the union
    /// member whose instance clip carries only the ancestors.
    #[inline]
    fn base(&mut self, kind: u32, local_to_device: [f32; 8], clip: Option<DeviceClip>) -> Instance {
        let mut inst = Instance::new(kind);
        inst.affine = local_to_device;
        self.apply_clip(&mut inst, clip);
        inst
    }

    /// Writes `paint` onto `inst`, pushing a 1-stop `(grad, grad2)` record into
    /// `self.frame.stops` only when `has_grad_stop(paint.kind)` is true.
    #[inline]
    fn apply_paint(&mut self, inst: &mut Instance, paint: &PaintData) {
        inst.color = paint.color;
        inst.meta[1] = paint.kind;
        inst.meta[2] = paint.first_stop;
        inst.meta[3] |= paint.packed & 0x00ff_ffff;
        if has_grad_stop(paint.kind) {
            let idx = push_grad_stop(&mut self.frame.stops, paint.grad, paint.grad2);
            inst.set_grad_stop(idx);
        }
    }

    /// Clip state belongs to composition; coverage and glyph atlas UVs remain retained.
    #[inline]
    fn apply_clip(&mut self, inst: &mut Instance, clip: Option<DeviceClip>) {
        if let Some(clip) = clip {
            self.apply_some_clip(inst, clip);
        }
    }

    #[cold]
    #[inline(never)]
    fn apply_some_clip(&mut self, inst: &mut Instance, clip: DeviceClip) {
        let clip_inv = affine(clip.inv);
        let mut clip_shape = clip.shape;
        inst.meta[3] |= FLAG_HAS_CLIP << 24;
        if let Some(mask) = clip.mask {
            let cell = mask.cell();
            // A masked clip's shape is always a sharp rect, so
            // `aspect`/`exponent` — never read by its SDF — carry the
            // mask cell size for the shader's out-of-cell guard.
            inst.params[2] = cell.device[0];
            inst.params[3] = cell.device[1];
            clip_shape.aspect = cell.size[0];
            clip_shape.exponent = cell.size[1];
            inst.meta[3] |= FLAG_HAS_MASK << 24;
            match mask {
                ClipMask::Cell(cell) => {
                    inst.uv[2] = cell.atlas[0];
                    inst.uv[3] = cell.atlas[1];
                }
                ClipMask::Texture(..) => {
                    inst.meta[3] |= FLAG_MASK_TEXTURE << 24;
                }
                ClipMask::Pending(..) => {}
            }
        }
        let idx = if let Some(cached) = self.clip_stop
            && (cached as usize) + 2 <= self.frame.stops.len()
            && {
                let (inv, shape) =
                    crate::render::instance::read_clip_stops(&self.frame.stops, cached);
                inv.map(f32::to_bits) == clip_inv.map(f32::to_bits)
                    && bytemuck::bytes_of(&shape) == bytemuck::bytes_of(&clip_shape)
            } {
            cached
        } else {
            let idx = push_clip_stops(&mut self.frame.stops, clip_inv, clip_shape);
            self.clip_stop = Some(idx);
            idx
        };
        inst.set_clip_stop(idx);
    }

    /// Applies `clip` around `body`, merging axis-aligned rects and
    /// isolating for nested non-rect clips.
    fn with_clip(
        &mut self,
        shape: Option<&ShapeData>,
        mut body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let Some(shape_data) = shape else {
            return body(self, glyphs);
        };
        if let ShapeData::Path { elements, rule } = shape_data {
            return self.with_path_clip(elements, *rule, body, glyphs);
        }
        let Some(boxed) = box_shape(shape_data)? else {
            return Ok(());
        };
        let inv = (self.transform * boxed.extra).inverse();
        let aligned_rect = match shape_data {
            ShapeData::Rect(r) if axis_aligned(self.transform) => {
                Some(device_rect(self.transform, *r))
            }
            _ => None,
        };
        let clip = DeviceClip {
            inv,
            shape: boxed.shape,
            aligned_rect,
            mask: None,
        };
        self.run_clipped(clip, body, glyphs)
    }

    /// Runs `body` under `clip`, merging it with the current clip when the
    /// combination stays analytic (or singly masked), isolating otherwise.
    fn run_clipped(
        &mut self,
        clip: DeviceClip,
        mut body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        /// The merged axis-aligned rect clip for `cr ∩ dr`.
        fn merged_rect(cr: Rect, dr: Rect, mask: Option<ClipMask>) -> DeviceClip {
            let merged = cr.intersect(dr);
            let size = (merged.width().max(0.0), merged.height().max(0.0));
            let center = merged.center();
            let half = [
                f32_f64(size.0 / 2.0).max(0.0),
                f32_f64(size.1 / 2.0).max(0.0),
            ];
            DeviceClip {
                inv: Affine::translate(Vec2::new(-center.x, -center.y)),
                shape: Shape::rect(half),
                aligned_rect: Some(if size.0 <= 0.0 || size.1 <= 0.0 {
                    Rect::new(center.x, center.y, center.x, center.y)
                } else {
                    merged
                }),
                mask,
            }
        }
        match self.clip {
            None => {
                self.set_clip(Some(clip));
                body(self, glyphs)?;
                self.set_clip(None);
                Ok(())
            }
            // The current clip is masked: only an aligned rect merges
            // (keeping the mask); anything else isolates.
            Some(cur) if cur.mask.is_some() => {
                if clip.mask.is_none()
                    && let (Some(cr), Some(dr)) = (cur.aligned_rect, clip.aligned_rect)
                {
                    // A member's sample inside keeps the pre-merge clip:
                    // the merged clip's mask is `cur`'s, so its patch
                    // still resolves through `mask_pending`.
                    let outer = self.member_outer_clip.replace(cur);
                    self.set_clip(Some(merged_rect(cr, dr, cur.mask)));
                    let result = body(self, glyphs);
                    self.member_outer_clip = outer;
                    self.set_clip(Some(cur));
                    return result;
                }
                // Inside the isolated clip scope the member's sample
                // clip is `None`: the scratch's composite applies the
                // outer clip itself.
                let outer = self.member_outer_clip.take();
                let result = self.isolate(
                    Some(clip),
                    None,
                    1.0,
                    cherenkov::BlendMode::Normal,
                    cherenkov::BlendSpace::Linear,
                    body,
                    glyphs,
                );
                self.member_outer_clip = outer;
                result
            }
            Some(cur) => match (clip.mask, cur.aligned_rect, clip.aligned_rect) {
                // A new masked clip merges with an aligned rect clip (or
                // attaches to the current clip's analytic shape).
                (Some(mask), Some(cr), Some(dr)) => {
                    let outer = self.member_outer_clip.replace(cur);
                    self.set_clip(Some(merged_rect(cr, dr, Some(mask))));
                    let result = body(self, glyphs);
                    self.member_outer_clip = outer;
                    self.set_clip(Some(cur));
                    result
                }
                (Some(mask), _, _) => {
                    let outer = self.member_outer_clip.replace(cur);
                    self.set_clip(Some(DeviceClip {
                        inv: cur.inv,
                        shape: cur.shape,
                        aligned_rect: cur.aligned_rect,
                        mask: Some(mask),
                    }));
                    let result = body(self, glyphs);
                    self.member_outer_clip = outer;
                    self.set_clip(Some(cur));
                    result
                }
                (None, Some(cr), Some(dr)) => {
                    let outer = self.member_outer_clip.replace(cur);
                    self.set_clip(Some(merged_rect(cr, dr, None)));
                    let result = body(self, glyphs);
                    self.member_outer_clip = outer;
                    self.set_clip(Some(cur));
                    result
                }
                _ => {
                    let outer = self.member_outer_clip.take();
                    let result = self.isolate(
                        Some(clip),
                        None,
                        1.0,
                        cherenkov::BlendMode::Normal,
                        cherenkov::BlendSpace::Linear,
                        body,
                        glyphs,
                    );
                    self.member_outer_clip = outer;
                    result
                }
            },
        }
    }

    /// A layer: push its transform, then clip, then isolate for opacity
    /// and blend, then content followed by children. The clip applies in
    /// `transform` space; content and children draw in
    /// `content_transform` space, which is where `scroll_offset` bites.
    fn layer(
        &mut self,
        id: LayerId,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        // A layer that shows nothing draws nothing beneath it, and no
        // capture point a drawn member reads lies beneath it.
        if self.anchor_scratch.hidden.skips(id) {
            return Ok(());
        }
        // Groups anchored at this layer each capture the backdrop
        // beneath it, taken at its paint-order position — before the
        // anchor's own content and children — and read the semantic
        // target directly, like an unanchored capture at the member.
        // `emit_capture` needs `&mut self`, so the groups are read back
        // by index instead of cloned out of the map.
        if !self.anchor_scratch.links.is_empty() {
            let start = self
                .anchor_scratch
                .links
                .partition_point(|&(anchor, _)| anchor.raw() < id.raw());
            let end = start
                + self.anchor_scratch.links[start..]
                    .partition_point(|&(anchor, _)| anchor.raw() == id.raw());
            for i in start..end {
                let gid = self.anchor_scratch.links[i].1;
                self.emit_capture(gid, self.semantic_target);
            }
        }
        let node = tree.layer(id);
        if self.projects(id, tree) {
            return self.projected_layer(id, node, glyphs);
        }
        let local_root = self.local.is_some_and(|(root, _)| root == id);
        let clip = if local_root && matches!(self.root_target, Target::Plane(_)) {
            None
        } else {
            node.clip.as_ref()
        };
        // A local root's opacity, blend and space apply when its image
        // composes. Every other layer composites in its declared space,
        // else in the space of the level it composites into.
        let (opacity, blend, declared_space) = if local_root {
            (1.0, cherenkov::BlendMode::Normal, None)
        } else {
            (node.opacity, node.blend, node.blend_space)
        };
        let backdrop = &node.backdrop;
        let saved = self.transform;
        let saved_exact = self.exact_transform;
        let saved_animating = self.animating;
        if !local_root {
            self.animating |= node.animating();
        }
        let (exact_transform, exact_content_space) = self.placement(id, node, saved_exact);
        self.exact_transform = exact_content_space;
        let (transform, content_space) = if self.animating {
            (
                cherenkov::snap_animating(exact_transform),
                cherenkov::snap_animating(exact_content_space),
            )
        } else {
            (exact_transform, exact_content_space)
        };
        self.transform = transform;
        let isolates = node.filter.is_some()
            // A promoted layer draws nothing: its opacity lives on its
            // system plane (`Placement::opacity`), never in an isolation.
            || (opacity < 1.0 && !self.promoted.contains(&id))
            || blend != cherenkov::BlendMode::Normal
            || declared_space.is_some_and(|space| space != self.current_space())
            // The root already renders into the surface target, and a
            // local root into its image.
            || (id != self.start(tree) && node.blends_within());
        if let Some(sample) = backdrop {
            let gid = sample.group().raw();
            let plan = &self.backdrops[&gid];
            if plan.first == id && plan.spec.anchor_layer().is_none() && !plan.regions.is_empty() {
                self.emit_capture(gid, self.semantic_target);
            }
        }
        // The part a promoted layer opens starts at its paint position,
        // ahead of its own clip scope: that scope holds only its children,
        // which paint above the plane, and may isolate against an
        // enclosing clip.
        if self.opens.contains(&id) {
            self.next_part();
        }
        let member_outer = std::mem::replace(&mut self.member_outer_clip, self.clip);
        let result = if let Some(content_effect) = &node.content_effect {
            self.content_effect_scope(
                id,
                node,
                tree,
                caches,
                glyphs,
                clip,
                content_space,
                (opacity, blend, self.resolve_space(declared_space)),
                content_effect,
            )
        } else {
            self.layer_body(
                id,
                node,
                tree,
                caches,
                glyphs,
                clip,
                content_space,
                (opacity, blend, declared_space),
                isolates,
            )
        };
        self.member_outer_clip = member_outer;
        self.transform = saved;
        self.exact_transform = saved_exact;
        self.animating = saved_animating;
        result
    }

    /// Renders a non-projective layer's members. An unfiltered member's
    /// sample is its canvas's bottom-most content — the layer's opacity
    /// and blend cover it exactly like its items — while a filtered
    /// member composites as a whole too (#1974): when its opacity or
    /// blend is not a no-op an outer member scope composites at the
    /// member's opacity and blend — under the clip in force outside the
    /// member for a non-destructive blend, under the member clip for a
    /// destructive one — holding the sample, clipped at full strength,
    /// beside a nested filter scope over the items; the member's blend
    /// applies to the sample either way. The
    /// filter covers the member's items, never its sample.
    #[inline]
    fn resolve_space(&self, declared: Option<cherenkov::BlendSpace>) -> cherenkov::BlendSpace {
        declared.unwrap_or_else(|| self.current_space())
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the layer walk's fixed context and isolation branches"
    )]
    fn layer_body(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        clip: Option<&ShapeData>,
        content_space: Affine,
        (opacity, blend, declared_space): (
            f32,
            cherenkov::BlendMode,
            Option<cherenkov::BlendSpace>,
        ),
        isolates: bool,
    ) -> Result<(), RenderError> {
        let layer_transform = self.transform;
        let layer_filter = node
            .filter
            .map(|filter| LayerFilter::for_node(filter, node.filter_space, layer_transform));
        // A filtered member whose opacity, blend or space is not a no-op
        // composites in two nested member scopes; the scope carries the
        // member's sample and filter by type.
        let member_scope = node.backdrop.as_ref().zip(layer_filter).filter(|_| {
            opacity < 1.0
                || blend != cherenkov::BlendMode::Normal
                || declared_space.is_some_and(|space| space != self.current_space())
        });
        match member_scope {
            Some((sample, filter)) => self.filtered_member_scope(
                id,
                node,
                tree,
                caches,
                glyphs,
                clip,
                content_space,
                (opacity, blend, self.resolve_space(declared_space)),
                sample,
                filter,
            ),
            None if isolates && node.filter.is_none() && !blend.is_destructive() => {
                if self.try_direct_producer_composite(
                    id,
                    node,
                    caches,
                    glyphs,
                    clip,
                    content_space,
                    (opacity, blend, declared_space),
                ) {
                    return Ok(());
                }
                // The layer clip applies inside the scratch only; the composite
                // runs under the clip in force outside the layer. A member's
                // sample is its canvas's bottom-most content: the layer's
                // opacity and blend apply to it exactly as to its items,
                // once.
                self.isolate(
                    None,
                    None,
                    opacity,
                    blend,
                    self.resolve_space(declared_space),
                    |s, glyphs| {
                        // As in the `None` arm below: a union member's
                        // sample composites under the ancestors only, so
                        // it emits before the member clip scope opens —
                        // a member clip that isolates cannot clip its
                        // bridge and band to the member's own shape.
                        let union_member = node
                            .backdrop
                            .as_ref()
                            .is_some_and(|sample| s.union_member(sample.group().raw(), id));
                        if union_member && let Some(sample) = &node.backdrop {
                            s.emit_backdrop_sample(sample, id)?;
                        }
                        s.with_clip(
                            clip,
                            |s, glyphs| {
                                s.transform = content_space;
                                if let Some(sample) = &node.backdrop
                                    && !union_member
                                {
                                    s.emit_backdrop_sample(sample, id)?;
                                }
                                s.layer_items(id, node, tree, caches, glyphs)
                            },
                            glyphs,
                        )
                    },
                    glyphs,
                )
            }
            None => {
                // A union member's sample composites under the ancestors
                // only — the ownership-weighted union field replaces its
                // clip coverage — so a non-destructive member emits it
                // before the member clip scope opens: a member clip that
                // isolates (a masked ancestor clip it cannot merge, or a
                // non-rect clip) cannot clip the bridge and band to the
                // member's own shape. A destructive member's sample stays
                // inside: its operator domain is the member clip.
                let outside = node
                    .backdrop
                    .as_ref()
                    .is_some_and(|sample| self.union_member(sample.group().raw(), id))
                    && !blend.is_destructive();
                if outside && let Some(sample) = &node.backdrop {
                    self.emit_backdrop_sample(sample, id)?;
                }
                self.with_clip(
                    clip,
                    |s, glyphs| {
                        s.transform = content_space;
                        if let Some(sample) = &node.backdrop
                            && (node.filter.is_some() || !isolates)
                            && !outside
                        {
                            // An opaque `Normal`-blended filtered member's
                            // sample — or one nothing isolates — lands in
                            // the enclosing target at full strength: the
                            // member's filter never covers it.
                            s.emit_backdrop_sample(sample, id)?;
                        }
                        if isolates {
                            let inner = s.clip;
                            s.isolate(
                                inner,
                                layer_filter,
                                opacity,
                                blend,
                                s.resolve_space(declared_space),
                                |s, glyphs| {
                                    if let Some(sample) = &node.backdrop
                                        && node.filter.is_none()
                                        && !outside
                                    {
                                        // An unfiltered member's sample is
                                        // its canvas's bottom-most content.
                                        s.emit_backdrop_sample(sample, id)?;
                                    }
                                    s.layer_items(id, node, tree, caches, glyphs)
                                },
                                glyphs,
                            )
                        } else {
                            s.layer_items(id, node, tree, caches, glyphs)
                        }
                    },
                    glyphs,
                )
            }
        }
    }

    /// Fast path for a pixel-aligned leaf `GpuContent` binding: its ring
    /// buffer is already a `WORKING_FORMAT` linear texture of the exact layer
    /// size, so compositing it directly skips both allocating an isolation
    /// scratch target and copying into it.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors layer_body's fixed walk context"
    )]
    fn try_direct_producer_composite(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        caches: &FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        clip: Option<&ShapeData>,
        content_space: Affine,
        (opacity, blend, declared_space): (
            f32,
            cherenkov::BlendMode,
            Option<cherenkov::BlendSpace>,
        ),
    ) -> bool {
        if !self.isolations.is_empty()
            || clip.is_some()
            || node.backdrop.is_some()
            || node.blends_within()
            || !node.children.is_empty()
            || self.promoted.contains(&id)
            || caches.contains_key(&id)
            || self.resolve_space(declared_space) != cherenkov::BlendSpace::Linear
        {
            return false;
        }
        let Some(binding) = glyphs.content.get(&id) else {
            return false;
        };
        if !binding.direct || binding.size.0 == 0 || binding.size.1 == 0 {
            return false;
        }
        let [sx, ky, kx, sy, tx, ty] = content_space.as_coeffs();
        let w = f64::from(binding.size.0);
        let h = f64::from(binding.size.1);
        let rx = tx.round();
        let ry = ty.round();
        if (sx - 1.0).abs() * w > 1e-3
            || ky.abs() * w > 1e-3
            || kx.abs() * h > 1e-3
            || (sy - 1.0).abs() * h > 1e-3
            || (tx - rx).abs() > 1e-3
            || (ty - ry).abs() > 1e-3
            || rx < 0.0
            || ry < 0.0
            || rx + w > f64::from(self.width)
            || ry + h > f64::from(self.height)
        {
            return false;
        }
        let pid = binding.producer();
        self.frame.content.push((pid, binding.size));
        self.frame.external.push(pid);
        if self.frame.compact_glyphs.is_active() {
            self.frame.materialize_compact_glyphs();
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "checked non-negative integer origin within surface bounds"
        )]
        let region = [rx as u32, ry as u32, binding.size.0, binding.size.1];
        let needs_backdrop_copy = blend != cherenkov::BlendMode::Normal
            || cherenkov::BlendSpace::Linear != self.current_space();
        if needs_backdrop_copy {
            let target = self.current_target();
            let reuse_empty_clear = self.frame.open.as_ref().is_some_and(|open| {
                open.target == target
                    && open.ranges.is_empty()
                    && open.clear.is_some()
                    && open.backdrop_copy.is_none()
            }) && !self.frame.passes.iter().any(|p| p.target == target);
            if !reuse_empty_clear {
                self.begin_pass(target, None);
            }
            if let Some(open) = &mut self.frame.open {
                open.backdrop_copy = Some(region);
            }
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "region origin fits surface bounds"
        )]
        let origin = [region[0] as f32, region[1] as f32];
        self.emit_composite(
            Source::Producer(pid),
            origin,
            opacity,
            region,
            blend,
            cherenkov::BlendSpace::Linear,
        );
        true
    }

    /// Isolates a layer carrying a content effect shader, renders its items
    /// under the layer's analytic clip into a scratch, and composites the
    /// scratch through `content_effect` without double-refracting any
    /// backdrop behind it.
    #[expect(
        clippy::too_many_arguments,
        reason = "the layer walk's fixed context, matching layer_body"
    )]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface extent fits u32"
    )]
    fn content_effect_scope(
        &mut self,
        id: LayerId,
        node: &LayerNode,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        clip: Option<&ShapeData>,
        content_space: Affine,
        (opacity, blend, space): (f32, BlendMode, BlendSpace),
        effect: &ContentShaderEffect,
    ) -> Result<(), RenderError> {
        if effect.uniforms.len() > 64
            || !effect.uniforms.iter().all(|v| v.is_finite())
            || !(effect.reach().is_finite() && effect.reach() >= 0.0)
        {
            return Err(RenderError::Render(
                "content shader effect needs at most 64 finite uniforms and a finite non-negative reach"
                    .into(),
            ));
        }
        let Some(clip_shape) = clip else {
            return Err(RenderError::Unsupported(names::CONTENT_EFFECT_SDF_PATH));
        };
        if matches!(clip_shape, ShapeData::Path { .. }) {
            return Err(RenderError::Unsupported(names::CONTENT_EFFECT_SDF_PATH));
        }
        let Some(boxed) = box_shape(clip_shape)? else {
            return Ok(());
        };
        let layer_transform = self.transform;
        let member_clip = DeviceClip {
            inv: (layer_transform * boxed.extra).inverse(),
            shape: boxed.shape,
            aligned_rect: match clip_shape {
                ShapeData::Rect(r) if axis_aligned(layer_transform) => {
                    Some(device_rect(layer_transform, *r))
                }
                _ => None,
            },
            mask: None,
        };
        let member_bounds = clip_device_bounds(layer_transform, clip_shape)?;
        let draw_region = clip_region(Some(member_clip), self.width as u32, self.height as u32);
        if draw_region[2] == 0 || draw_region[3] == 0 {
            return Ok(());
        }
        let needs_outer = self.clip.is_some() || blend != BlendMode::Normal;
        if needs_outer {
            self.isolate(
                None,
                None,
                opacity,
                blend,
                space,
                |s, glyphs| {
                    if let Some(sample) = &node.backdrop {
                        s.run_clipped(
                            member_clip,
                            |s, _| s.emit_backdrop_sample(sample, id),
                            glyphs,
                        )?;
                    }
                    s.emit_content_effect_isolated(
                        id,
                        node,
                        tree,
                        caches,
                        glyphs,
                        layer_transform,
                        content_space,
                        member_clip,
                        member_bounds,
                        draw_region,
                        1.0,
                        space,
                        effect,
                    )
                },
                glyphs,
            )
        } else {
            if let Some(sample) = &node.backdrop {
                self.run_clipped(
                    member_clip,
                    |s, _| s.emit_backdrop_sample(sample, id),
                    glyphs,
                )?;
            }
            self.emit_content_effect_isolated(
                id,
                node,
                tree,
                caches,
                glyphs,
                layer_transform,
                content_space,
                member_clip,
                member_bounds,
                draw_region,
                opacity,
                space,
                effect,
            )
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the isolated content-effect pass's geometry, style and walk state"
    )]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface and region coordinates fit u32"
    )]
    fn emit_content_effect_isolated(
        &mut self,
        id: LayerId,
        node: &LayerNode,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        layer_transform: Affine,
        content_space: Affine,
        member_clip: DeviceClip,
        member_bounds: Rect,
        draw_region: [u32; 4],
        opacity: f32,
        space: BlendSpace,
        effect: &ContentShaderEffect,
    ) -> Result<(), RenderError> {
        self.depth += 1;
        let scratch = self.depth - 1;
        let (outer_clip, outer_member_clip) = (self.clip, self.member_outer_clip.take());
        self.set_clip(Some(member_clip));
        let passes_start = self.frame.passes.len();
        let filters_start = self.frame.filter_scopes.len();
        if self.scratch_space.len() <= scratch {
            self.scratch_space.resize(scratch + 1, BlendSpace::Linear);
        }
        self.scratch_space[scratch] = space;
        self.begin_pass(Target::Scratch(scratch), Some([0.0; 4]));
        let saved_capture = self.capture_isolation;
        let saved_target = self.semantic_target;
        let saved_scratches = take(&mut self.looked_through_scratches);
        self.capture_isolation = false;
        self.semantic_target = Target::Scratch(scratch);
        self.space_stack.push(space);

        self.transform = content_space;
        let result = self.layer_items(id, node, tree, caches, glyphs);

        self.space_stack.pop();
        self.finish_pass();
        self.depth -= 1;
        self.set_clip(outer_clip);
        self.member_outer_clip = outer_member_clip;
        let inner_capture = self.capture_isolation;
        self.capture_isolation |= saved_capture;
        self.semantic_target = saved_target;
        self.looked_through_scratches = saved_scratches;
        self.transform = layer_transform;
        result?;

        let last_pass = self.frame.passes.len() - 1;
        let filter_pass = node.filter.map(|_| last_pass);
        let filter_key = node.filter.map(|f| FilterKey::Layer(f.raw()));
        let has_descendant_filters = self.frame.filter_scopes.len() > filters_start;
        let scratch_region = if let Some(key) = filter_key {
            self.frame.filters.push((last_pass, key));
            if node.filter_space == cherenkov::FilterSpace::Local {
                self.frame
                    .filter_transforms
                    .push((last_pass, layer_transform));
            }
            [0, 0, self.width as u32, self.height as u32]
        } else if inner_capture {
            [0, 0, self.width as u32, self.height as u32]
        } else {
            draw_region
        };
        for pass in &mut self.frame.passes[passes_start..] {
            if pass.target == Target::Scratch(scratch) {
                pass.region = scratch_region;
            }
        }
        let mut inst = self.build_content_effect_instance(
            layer_transform,
            member_clip,
            member_bounds,
            draw_region,
            scratch_region,
            opacity,
            space,
            effect,
        );
        self.begin_pass(self.current_target(), None);
        let explicit = space != self.current_space();
        let mut pipeline = PipelineKind::ContentEffect {
            id: effect.shader.raw(),
            replace: explicit,
        };
        if explicit {
            self.open_member_blend_pass(&mut inst, &mut pipeline);
        }
        let (composite_pass, composite_inst) =
            (self.frame.passes.len(), self.frame.instances.len());
        self.set_source(Some(Source::Scratch(scratch)));
        self.set_pipeline(pipeline);
        self.push_instance(&inst);
        self.set_pipeline(PipelineKind::SrcOver);
        self.set_source(None);
        if filter_key.is_some() || has_descendant_filters {
            self.push_filter_scope(
                scratch,
                passes_start,
                last_pass,
                filter_pass,
                filter_key,
                composite_pass,
                composite_inst,
                if inner_capture {
                    FilterScopeBounds::FullSurface
                } else {
                    FilterScopeBounds::Tight
                },
                FilterScopeComposite::ContentEffect,
                false,
                None,
            );
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::cast_precision_loss,
        reason = "packs device geometry and uniforms for the isolated content-effect quad"
    )]
    fn build_content_effect_instance(
        &mut self,
        layer_transform: Affine,
        member_clip: DeviceClip,
        member_bounds: Rect,
        draw_region: [u32; 4],
        scratch_region: [u32; 4],
        opacity: f32,
        space: BlendSpace,
        effect: &ContentShaderEffect,
    ) -> Instance {
        let mut inst = self.base(KIND_SPAN, affine(layer_transform), Some(member_clip));
        inst.bounds = [
            draw_region[0] as f32,
            draw_region[1] as f32,
            (draw_region[0] + draw_region[2]) as f32,
            (draw_region[1] + draw_region[3]) as f32,
        ];
        inst.meta[1] = PAINT_BACKDROP;
        inst.params[1] = opacity;
        let grad_stop = push_grad_stop(
            &mut self.frame.stops,
            [scratch_region[0] as f32, scratch_region[1] as f32, 1.0, 1.0],
            [
                scratch_region[2] as f32,
                scratch_region[3] as f32,
                f32_f64(member_bounds.width()),
                f32_f64(member_bounds.height()),
            ],
        );
        inst.set_grad_stop(grad_stop);
        inst.color[0] = effect.recording_scale().get();
        let (first, count) = self.push_effect_uniforms(&effect.uniforms);
        inst.meta[2] = first;
        inst.meta[3] |= EFFECT_CONTENT | (count << 8);
        if space == BlendSpace::SrgbEncoded {
            inst.meta[3] |= FLAG_TEX_SRGB << 24;
        }
        inst
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "records post-order filter scope indices and positive lowering extent"
    )]
    fn push_filter_scope(
        &mut self,
        scratch: usize,
        passes_start: usize,
        last_pass: usize,
        filter_pass: Option<usize>,
        filter: Option<FilterKey>,
        composite_pass: usize,
        composite_inst: usize,
        bounds: FilterScopeBounds,
        composite: FilterScopeComposite,
        needs_backdrop_copy: bool,
        prior_backdrop_copy: Option<[u32; 4]>,
    ) {
        self.frame.filter_scopes.push(FilterScope {
            target: Target::Scratch(scratch),
            passes_start,
            last_pass,
            filter_pass,
            filter,
            composite_pass,
            composite_inst,
            bounds,
            composite,
            needs_backdrop_copy,
            prior_backdrop_copy,
            extent: (self.width as u32, self.height as u32),
        });
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "stop offsets and uniform counts fit u32"
    )]
    fn push_effect_uniforms(&mut self, uniforms: &[f32]) -> (u32, u32) {
        let first = self.frame.stops.len() as u32;
        let mut count = 0u32;
        for chunk in uniforms.chunks(4) {
            let mut v = [0.0; 4];
            v[..chunk.len()].copy_from_slice(chunk);
            self.frame.stops.push(Stop {
                color: v,
                offset: 0.0,
                pad: [0.0; 3],
            });
            count += 1;
        }
        (first, count)
    }

    /// A filtered member whose opacity or blend is not a no-op
    /// composites in two nested scopes: the outer member scope
    /// composites at the member's opacity and blend, holding the
    /// backdrop sample at full strength — outside the filter — beside
    /// a nested filter scope covering the member's items at opacity 1,
    /// `Normal` blend. The member clip applies inside the member scope,
    /// like the unfiltered member's: a non-destructive composite runs
    /// under the ancestor clip, so the edge coverage multiplies once; a
    /// destructive composite carries the member clip as its operator
    /// domain.
    #[expect(
        clippy::too_many_arguments,
        reason = "the layer walk's fixed context, not real complexity"
    )]
    fn filtered_member_scope(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
        clip: Option<&ShapeData>,
        content_space: Affine,
        (opacity, blend, space): (f32, cherenkov::BlendMode, cherenkov::BlendSpace),
        sample: &cherenkov::BackdropSample,
        filter: LayerFilter,
    ) -> Result<(), RenderError> {
        // The member scope's contents: the sample at full strength —
        // outside the filter — beside a nested filter scope over the
        // member's items at opacity 1, `Normal` blend, in the member's
        // space.
        let mut body = |s: &mut Self, glyphs: &GlyphContext<'_>| {
            s.emit_backdrop_sample(sample, id)?;
            let inner = s.clip;
            s.isolate(
                inner,
                Some(filter),
                1.0,
                cherenkov::BlendMode::Normal,
                space,
                |s, glyphs| s.layer_items(id, node, tree, caches, glyphs),
                glyphs,
            )
        };
        if blend.is_destructive() {
            self.with_clip(
                clip,
                |s, glyphs| {
                    s.transform = content_space;
                    let inner = s.clip;
                    s.isolate_direct(inner, None, opacity, blend, space, &mut body, glyphs)
                },
                glyphs,
            )
        } else {
            self.isolate_direct(
                None,
                None,
                opacity,
                blend,
                space,
                |s, glyphs| {
                    s.with_clip(
                        clip,
                        |s, glyphs| {
                            s.transform = content_space;
                            body(s, glyphs)
                        },
                        glyphs,
                    )
                },
                glyphs,
            )
        }
    }

    /// A projective layer composes its completed local image with one
    /// quad: the image already carries the layer's content, clip and
    /// filter, so the sample draws under the ancestor clip only, and the
    /// layer's opacity and blend apply once. A destructive blend keeps its
    /// operator domain: the ancestor clip intersected with the projected
    /// layer clip, never the image's alpha.
    fn projected_layer(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        // The local image is reconstructed in the linear working space;
        // a projective layer composites in no other.
        if node.blend_space == Some(cherenkov::BlendSpace::SrgbEncoded) {
            return Err(RenderError::Unsupported(names::PROJECTIVE_BLEND_SPACE));
        }
        let Some(placement) = self.projected.get(&id).copied() else {
            // No area this frame: behind the viewer, edge-on or off the
            // raster.
            return Ok(());
        };
        self.projective_draws += 1;
        // Over a level storing another space the image is a linear
        // island: it composites into a linear isolation, which composites
        // across the spaces with the layer's opacity and blend.
        let island = self.current_space() != cherenkov::BlendSpace::Linear;
        let emit = |s: &mut Self, glyphs: &GlyphContext<'_>| {
            if island {
                s.isolate_direct(
                    None,
                    None,
                    node.opacity,
                    node.blend,
                    cherenkov::BlendSpace::Linear,
                    |s, _| {
                        s.emit_projected(
                            &placement,
                            1.0,
                            cherenkov::BlendMode::Normal,
                            cherenkov::BlendSpace::Linear,
                        );
                        Ok(())
                    },
                    glyphs,
                )
            } else {
                s.emit_projected(
                    &placement,
                    node.opacity,
                    node.blend,
                    cherenkov::BlendSpace::Linear,
                );
                Ok(())
            }
        };
        if !node.blend.is_destructive() {
            return emit(self, glyphs);
        }
        let clip = node
            .clip
            .as_ref()
            .expect("a planned projective layer has a clip");
        let viewport =
            Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height)).inflate(1.0, 1.0);
        let Some((outline, rule)) = cherenkov::lowering::projective::project_clip(
            &placement.to_parent,
            clip,
            path::FLATTEN / placement.density,
            viewport,
        ) else {
            // A clip without area bounds the operator to nothing.
            return Ok(());
        };
        let saved = std::mem::replace(&mut self.transform, Affine::IDENTITY);
        let result = self.with_path_clip(outline.elements(), rule, emit, glyphs);
        self.transform = saved;
        result
    }

    /// The projective composite quad over `placement`'s region under the
    /// current clip. A blended composite first opens a pass whose backdrop
    /// copy of the region it reads, and writes its result verbatim.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "regions fit the f32 raster space and stop counts fit u32"
    )]
    fn emit_projected(
        &mut self,
        placement: &Placement,
        opacity: f32,
        blend: cherenkov::BlendMode,
        source_space: cherenkov::BlendSpace,
    ) {
        let [x0, y0, x1, y1] = placement.bounds;
        let code = blend_code(blend);
        if code != 0 {
            self.begin_pass(self.current_target(), None);
            if let Some(open) = &mut self.frame.open {
                open.backdrop_copy = Some([x0, y0, x1 - x0, y1 - y0]);
            }
        }
        let mut inst = self.base(KIND_SPAN, affine(Affine::IDENTITY), self.clip);
        inst.bounds = [x0 as f32, y0 as f32, x1 as f32, y1 as f32];
        inst.meta[1] = PAINT_PROJECTIVE;
        inst.params[1] = opacity;
        let records = placement.record();
        let affine_fast = code == 0
            && ((inst.meta[3] >> 24) & (FLAG_HAS_CLIP | FLAG_HAS_MASK)) == 0
            && records[2].pad[0] != 0.0;
        if affine_fast {
            let inv_z = records[2].pad[1];
            let mut r0 = [
                records[0].color[0] * inv_z,
                records[0].color[1] * inv_z,
                records[0].color[2] * inv_z,
            ];
            let mut r1 = [
                records[1].color[0] * inv_z,
                records[1].color[1] * inv_z,
                records[1].color[2] * inv_z,
            ];
            if placement.tile.is_none() {
                let gx = x0 as f32;
                let gy = y0 as f32;
                r0[2] -= r0[0].mul_add(gx, r0[1] * gy);
                r1[2] -= r1[0].mul_add(gx, r1[1] * gy);
            }
            inst.meta[2] = u32::MAX;
            inst.affine = [
                r0[0],
                r0[1],
                r0[2],
                r1[0],
                r1[1],
                r1[2],
                records[2].offset,
                0.0,
            ];
            inst.color = [
                records[0].offset,
                records[0].pad[0],
                records[0].pad[1],
                records[0].pad[2],
            ];
            inst.uv = [records[1].offset, records[1].pad[0], 0.0, 0.0];
        } else {
            // The homography's evaluation origin and the backdrop's texel
            // origin.
            let grad_stop = push_grad_stop(
                &mut self.frame.stops,
                [x0 as f32, y0 as f32, 0.0, 0.0],
                [0.0; 4],
            );
            inst.set_grad_stop(grad_stop);
            inst.meta[2] = self.frame.stops.len() as u32;
            self.frame.stops.extend(records);
        }
        if placement.tile.is_some() {
            inst.meta[3] |= FLAG_PICTURE_TILE << 24;
        }
        inst.meta[3] |= code << BLEND_CODE_SHIFT;
        // An image storing encoded values samples in that space: a
        // retained picture realized in an encoded pass.
        if source_space == cherenkov::BlendSpace::SrgbEncoded {
            inst.meta[3] |= FLAG_TEX_SRGB << 24;
        }
        self.set_pipeline(PipelineKind::Projective {
            replace: code != 0,
            affine: affine_fast,
        });
        self.set_source(Some(Source::Projected(placement.key)));
        self.push_instance(&inst);
        self.set_source(None);
        self.set_pipeline(PipelineKind::SrcOver);
    }

    /// Content first, then children — the engine's layer ordering.
    #[expect(
        clippy::too_many_lines,
        reason = "streaming and retained layer content lowering share one entry point"
    )]
    fn layer_items(
        &mut self,
        id: LayerId,
        node: &cherenkov::LayerNode,
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let binding = (!glyphs.content.is_empty())
            .then(|| glyphs.content.get(&id))
            .flatten();
        if let Some(binding) = binding {
            // The frame's drawn bindings, whether the layer composites
            // in-engine or promotes to a plane: the redraw check and
            // `update_producer_wakes` read them from the lowered frame.
            self.frame.content.push((binding.producer(), binding.size));
        }
        if !self.promoted.is_empty() && self.promoted.contains(&id) {
            for &child in &node.children {
                self.layer(child, tree, caches, glyphs)?;
            }
            return Ok(());
        }
        if let Some(content) = caches.get_mut(&id) {
            let mut streamed = false;
            if let Some(pic) = content.stream.as_ref() {
                let saved_replaced = content.replaced_this_frame;
                let saved_streak = content.replace_streak;
                let saved_last_transform = content.last_transform;
                let saved_stream_revision = content.stream_revision;
                let prev_commands = self.frame.commands.len();
                let prev_sources = self.frame.command_sources.len();
                let prev_instances = self.frame.instance_len();
                let prev_stops = self.frame.stops.len();
                let prev_compact_candidates = self.frame.compact_glyph_candidates;
                let prev_open = self.frame.open.as_ref().map(OpenPass::checkpoint);
                let prev_pending = self.pending.len();
                let prev_cell_patches = self.cell_patches.len();
                let prev_mask_patches = self.mask_patches.len();
                let prev_epatch = self.emission_patches.len();
                let prev_glyphs = self.glyphs;
                let prev_paths = self.paths;
                let prev_has_volatile = self.has_volatile_glyphs;
                let prev_run_misses = self.run_misses;
                let stream_rev = match content.stream_revision {
                    Some((rev, tf)) if !content.replaced_this_frame && tf == self.transform => rev,
                    _ => self.frame.revision,
                };
                if std::mem::take(&mut content.replaced_this_frame) {
                    content.replace_streak = content.replace_streak.saturating_add(1);
                } else {
                    content.replace_streak = 0;
                }
                content.last_transform = Some(self.transform);
                self.stream_needs_retained = false;
                let range = self.stream_commands(
                    id,
                    pic.display_list(),
                    &mut content.storage,
                    glyphs,
                    stream_rev,
                )?;
                if self.stream_needs_retained {
                    self.stream_needs_retained = false;
                    self.frame.commands.truncate(prev_commands);
                    self.frame.command_sources.truncate(prev_sources);
                    if self.frame.compact_glyphs.is_active() {
                        self.frame.compact_glyphs.truncate(prev_instances);
                    } else {
                        self.frame.instances.truncate(prev_instances);
                    }
                    self.frame.stops.truncate(prev_stops);
                    self.frame.compact_glyph_candidates = prev_compact_candidates;
                    if let (Some(open), Some(checkpoint)) = (&mut self.frame.open, prev_open) {
                        open.rewind(&checkpoint);
                    }
                    for raster in &self.pending[prev_pending..] {
                        match raster {
                            glyph::PendingRaster::Glyph { key, .. } => {
                                self.anchor_scratch.pending_glyphs.remove(key);
                            }
                            glyph::PendingRaster::ShadowMask { key, .. } => {
                                self.anchor_scratch.pending_shadow_masks.remove(key);
                                self.anchor_scratch.last_shadow_mask = None;
                            }
                            _ => {}
                        }
                    }
                    self.pending.truncate(prev_pending);
                    self.cell_patches.truncate(prev_cell_patches);
                    self.mask_patches.truncate(prev_mask_patches);
                    self.emission_patches.truncate(prev_epatch);
                    self.glyphs = prev_glyphs;
                    self.paths = prev_paths;
                    self.has_volatile_glyphs = prev_has_volatile;
                    self.run_misses = prev_run_misses;
                    content.replaced_this_frame = saved_replaced;
                    content.replace_streak = saved_streak;
                    content.last_transform = saved_last_transform;
                    content.stream_revision = saved_stream_revision;
                    content.stream_rejected = true;
                    content.flush_stream();
                    let empty_text = cherenkov::TextLayouts::default();
                    content.retained.prepare(
                        &mut super::prepared::Lowerer {
                            fonts: glyphs.fonts,
                            images: glyphs.images,
                            pending: &mut self.pending,
                        },
                        &empty_text,
                    )?;
                } else {
                    content.stream_revision = Some((stream_rev, self.transform));
                    content.range = Some(range);
                    self.layers_composed += 1;
                    streamed = true;
                }
            }
            if !streamed && self.frame.compact_glyphs.is_active() {
                streamed = self.try_lower_retained_compact(id, content, glyphs)?;
            }
            if !streamed {
                let (ops, emissions, source) = content.retained.prepared_source();
                content.storage.retain_gpu_paths(ops);
                content.storage.compact(emissions);
                let changed = if ops.len() > 1 {
                    let saved_volatile = self.layer_volatile;
                    if std::mem::take(&mut content.replaced_this_frame) {
                        content.replace_streak = content.replace_streak.saturating_add(1);
                    } else {
                        content.replace_streak = 0;
                    }
                    if content.last_transform == Some(self.transform) {
                        content.transform_streak = 0;
                    } else {
                        if content.last_transform.is_some() {
                            content.transform_streak = content.transform_streak.saturating_add(1);
                        }
                        content.last_transform = Some(self.transform);
                    }
                    self.layer_volatile =
                        content.replace_streak >= 3 || content.transform_streak >= 3;
                    let result = self.ops(
                        source,
                        ops,
                        emissions,
                        &mut content.storage,
                        (id, 0..ops.len()),
                        glyphs,
                    );
                    self.layer_volatile = saved_volatile;
                    result?
                } else {
                    content.replaced_this_frame = false;
                    self.ops(
                        source,
                        ops,
                        emissions,
                        &mut content.storage,
                        (id, 0..ops.len()),
                        glyphs,
                    )?
                };
                content.storage.geometry.reconcile(emissions, changed);
                self.layers_composed += u32::from(changed);
            }
        }
        if let Some(binding) = binding {
            if self.frame.compact_glyphs.is_active() {
                self.frame.materialize_compact_glyphs();
            }
            // Every binding of the producer samples its current frame:
            // the drawn quad is the binding's own size, the frame is the
            // rendered ring buffer or the submitted planes. The quad is
            // emitted whether or not a frame has landed yet — the frame
            // lands after the lower — and the draw is skipped while the
            // producer has no current frame.
            if binding.size.0 != 0 && binding.size.1 != 0 {
                self.frame.external.push(binding.producer());
                let bounds = Rect::new(
                    0.0,
                    0.0,
                    f64::from(binding.size.0),
                    f64::from(binding.size.1),
                );
                if let Some(boxed) = box_shape(&ShapeData::Rect(bounds))? {
                    let transform = self.transform * boxed.extra;
                    let mut inst = self.base(KIND_FILL, affine(transform), self.clip);
                    let margin = self.margin(self.transform);
                    let b = boxed.bounds.inflate(margin, margin);
                    inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
                    inst.shape = boxed.shape;
                    // `cell.zw` carries the quad's own size: the fragment
                    // scales the frame's pixel coordinate by
                    // `params.dims / quad` when the binding's size is
                    // not the frame's (#264).
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "a binding size is a pixel extent within the device limit"
                    )]
                    let quad = [binding.size.0 as f32, binding.size.1 as f32, 0.0, 0.0];
                    inst.uv = quad;
                    self.set_image(Some(ImageSource::Content(binding.producer())));
                    self.push_shaped(inst, transform, boxed.bounds, margin);
                    // The frame draw is its own range: following siblings
                    // must not join it, so the bound image returns to none.
                    self.set_image(None);
                }
            }
        }
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if node.children.len() >= 4
            && self.try_stream_children_parallel(&node.children, tree, caches, glyphs)?
        {
            return Ok(());
        }
        for child in &node.children {
            self.layer(*child, tree, caches, glyphs)?;
        }
        Ok(())
    }

    /// Compose retained ops under the sampled layer state. Only invalid leaf
    /// realizations produce new instances or coverage; scopes assemble passes.
    fn ops(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &mut [Realization<Emission>],
        storage: &mut EmissionStorage,
        (layer, range): (LayerId, Range<usize>),
        glyphs: &GlyphContext<'_>,
    ) -> Result<bool, RenderError> {
        let (mut changed, mut i) = (false, range.start);
        while i < range.end {
            match &ops[i] {
                Op::BeginPicture { .. } => {
                    let (next, realized) =
                        self.picture_ops(source, ops, emissions, storage, (layer, i), glyphs)?;
                    changed |= realized;
                    i = next;
                    continue;
                }
                Op::BeginClip { local, shape, end } => {
                    let saved = self.transform;
                    self.transform = saved * *local;
                    let body = |s: &mut Self, g: &GlyphContext<'_>| {
                        s.transform = saved;
                        changed |= s.ops(
                            source,
                            ops,
                            emissions,
                            storage,
                            (layer, i + 1..*end as usize),
                            g,
                        )?;
                        Ok(())
                    };
                    self.clip_scope(shape, body, glyphs)?;
                    self.transform = saved;
                    i = *end as usize;
                }
                Op::BeginIsolate {
                    opacity,
                    blend,
                    space,
                    filter,
                    end,
                } => {
                    let space = space.unwrap_or(self.current_space());
                    self.isolate(
                        None,
                        filter.map(LayerFilter::device),
                        *opacity,
                        *blend,
                        space,
                        |s, g| {
                            changed |= s.ops(
                                source,
                                ops,
                                emissions,
                                storage,
                                (layer, i + 1..*end as usize),
                                g,
                            )?;
                            Ok(())
                        },
                        glyphs,
                    )?;
                    i = *end as usize;
                }
                Op::BeginShadow { parameters, end } => {
                    self.silhouette_scope(
                        *parameters,
                        |s, g| {
                            changed |= s.ops(
                                source,
                                ops,
                                emissions,
                                storage,
                                (layer, i + 1..*end as usize),
                                g,
                            )?;
                            Ok(())
                        },
                        glyphs,
                    )?;
                    i = *end as usize;
                }
                Op::End => unreachable!("paired scopes consume their ends"),
                _ => {
                    let (end, run_changed) = self.command_run(
                        source,
                        ops,
                        emissions,
                        storage,
                        (layer, i..range.end),
                        glyphs,
                    )?;
                    changed |= run_changed;
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
        Ok(changed)
    }

    fn clip_scope(
        &mut self,
        shape: &ClipShape,
        body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        match shape {
            ClipShape::Empty => {}
            ClipShape::Boxed { extra, shape, rect } => {
                let clip = DeviceClip {
                    inv: (self.transform * *extra).inverse(),
                    shape: *shape,
                    aligned_rect: rect
                        .filter(|_| axis_aligned(self.transform))
                        .map(|r| device_rect(self.transform, r)),
                    mask: None,
                };
                self.run_clipped(clip, body, glyphs)?;
            }
            ClipShape::Path { elements, rule, .. } => {
                self.with_path_clip(elements, *rule, body, glyphs)?;
            }
        }
        Ok(())
    }

    /// Prepare independent CPU-route geometry and coverage emissions before
    /// ordered leaf emission. The pool owns pure geometry + strip raster work;
    /// atlas updates and painting stay here.
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[cold]
    #[inline(never)]
    fn prepare_paths(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &[Realization<Emission>],
        storage: &mut EmissionStorage,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let Some(preparation) = self.preparation else {
            return Ok(());
        };
        if self.coverage_route == path::CoverageRoute::Gpu {
            return Ok(());
        }
        let mut jobs = FxHashMap::default();
        let mut total_complexity = 0_usize;
        for (op, emission) in ops.iter().zip(emissions) {
            if matches!(
                op,
                Op::BeginPicture { .. }
                    | Op::BeginClip { .. }
                    | Op::BeginIsolate { .. }
                    | Op::BeginShadow { .. }
                    | Op::End
            ) {
                break;
            }
            let Op::Path {
                local,
                rule,
                outline,
                paint,
                complexity,
                ..
            } = op
            else {
                continue;
            };
            if emission.valid
                && emission
                    .data
                    .as_ref()
                    .is_some_and(|e| e.transform == self.transform)
                || matches!(paint, ResolvedPaint::Shader(_))
            {
                continue;
            }
            let raster = self.transform * *local;
            let outline = outline.get(source);
            if self.compute.is_some()
                && self.coverage_route == path::CoverageRoute::Automatic
                && outline.gpu_candidate(*complexity, raster)
            {
                continue;
            }
            let tolerance = path::FLATTEN / raster.spectral_norm().max(1e-12);
            let content = outline.content(tolerance);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "surface extents fit u32"
            )]
            let placement =
                path::placement(content, raster, (self.width as u32, self.height as u32));
            if glyphs.atlas.path(placement.key).is_some()
                || glyphs.atlas.path(placement.key_exact()).is_some()
                || self.pending_paths.contains_key(&placement.key)
                || self.pending_paths.contains_key(&placement.key_exact())
            {
                continue;
            }
            let key = GeometryKey::new(content, *rule, placement.raster);
            let digest = key.digest();
            if storage
                .geometry
                .entries
                .get(&digest)
                .is_some_and(|entry| entry.key == key)
                || !self.path_visible(outline.bounds(), raster)
            {
                continue;
            }
            let next_index = jobs.len();
            jobs.entry(key).or_insert_with(|| {
                total_complexity += complexity.weight();
                (next_index, digest, outline, placement, tolerance)
            });
        }
        // Small path batches finish faster inline than waking sleeping rayon
        // worker threads (especially on idle mobile E-cores).
        if jobs.len() < 8 && total_complexity < 512 {
            return Ok(());
        }
        let Some(pool) = preparation.get() else {
            return Ok(());
        };
        let surface = (f64::from(self.width), f64::from(self.height));
        let workers = &mut self.anchor_scratch.emit_workers;
        match pool.install(|| prepare_geometry_batch(jobs, surface, workers))? {
            PreparedBatch::Resolved(entries) => storage.geometry.entries.extend(entries),
            PreparedBatch::Emitted { active } => self.admit_prepared_paths(active, storage),
        }
        Ok(())
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[cold]
    #[inline(never)]
    fn admit_prepared_paths(&mut self, active: usize, storage: &mut EmissionStorage) {
        let total_texels: usize = self.anchor_scratch.emit_workers[..active]
            .iter()
            .map(|w| w.texels.len())
            .sum();
        self.path_arena.reserve(total_texels);
        let mut bases = [0usize; 64];
        let mut heap_bases = Vec::new();
        let bases_slice: &mut [usize] = if active <= bases.len() {
            &mut bases[..active]
        } else {
            heap_bases.resize(active, 0);
            &mut heap_bases
        };
        for (w, base_slot) in bases_slice.iter_mut().enumerate() {
            *base_slot = self.path_arena.len();
            self.path_arena
                .extend_from_slice(&self.anchor_scratch.emit_workers[w].texels);
        }
        // Each worker claimed strictly increasing index ranges, so every
        // worker's `outputs` is already sorted by slot index. Drain in slot
        // order across workers for deterministic pending admission.
        let mut cursors = [0usize; 64];
        let mut heap_cursors = Vec::new();
        let cursor_slice: &mut [usize] = if active <= cursors.len() {
            &mut cursors[..active]
        } else {
            heap_cursors.resize(active, 0);
            &mut heap_cursors
        };
        loop {
            let mut next_worker = None;
            let mut next_slot = usize::MAX;
            for (w, &cur) in cursor_slice.iter().enumerate() {
                let outputs = &self.anchor_scratch.emit_workers[w].outputs;
                if let Some((slot_idx, ..)) = outputs.get(cur)
                    && *slot_idx < next_slot
                {
                    next_slot = *slot_idx;
                    next_worker = Some(w);
                }
            }
            let Some(w) = next_worker else {
                break;
            };
            let cur = cursor_slice[w];
            cursor_slice[w] = cur + 1;
            let base = bases_slice[w];
            let (digest, entry, emitted) = self.anchor_scratch.emit_workers[w].outputs[cur]
                .1
                .take()
                .expect("each work-stolen slot is admitted once");
            storage.geometry.entries.insert(digest, entry);
            if let Some(PreparedPathEmit {
                key: path_key,
                emit,
                mut cells,
            }) = emitted
                && !self.pending_paths.contains_key(&path_key)
            {
                if base > 0 {
                    for (_, _, range) in &mut cells {
                        range.start += base;
                        range.end += base;
                    }
                }
                let pending = u32::try_from(self.pending.len()).expect("pending count fits u32");
                self.pending.push(PendingRaster::Path {
                    key: path_key,
                    emit,
                    cells,
                });
                self.pending_paths.insert(path_key, pending);
                self.paths += 1;
            }
        }
        for worker in &mut self.anchor_scratch.emit_workers[..active] {
            worker.outputs.clear();
        }
    }

    /// Prepare independent missing glyphs across the remaining `Op::Glyphs`
    /// in a command run so outline extraction, winding resolution and
    /// rasterization deduplicate globally and run in parallel on the
    /// preparation pool.
    #[cold]
    #[inline(never)]
    fn prepare_glyphs(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &[Realization<Emission>],
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let mut outline_index: FxHashMap<glyph::GlyphOutlineKey, usize> = FxHashMap::default();
        let mut outlines: Vec<glyph::GlyphOutlineJob<'_>> = Vec::new();
        let mut seen_cells: rustc_hash::FxHashSet<glyph::GlyphKey> =
            rustc_hash::FxHashSet::default();
        let mut cells: Vec<glyph::GlyphCellJob> = Vec::new();
        let visible = self.visible_rect();
        for (op, emission) in ops.iter().zip(emissions) {
            if matches!(
                op,
                Op::BeginPicture { .. }
                    | Op::BeginClip { .. }
                    | Op::BeginIsolate { .. }
                    | Op::BeginShadow { .. }
                    | Op::End
            ) {
                break;
            }
            let Op::Glyphs {
                local, bounds, run, ..
            } = op
            else {
                continue;
            };
            if emission.valid
                && emission
                    .data
                    .as_ref()
                    .is_some_and(|e| e.transform == self.transform)
            {
                continue;
            }
            let run_transform = self.transform * *local;
            if Self::device_bbox_fast(run_transform, *bounds)
                .inflate(2.0, 2.0)
                .intersect(visible)
                .is_zero_area()
            {
                continue;
            }
            let run = run.get(source);
            let Some(font) = glyphs.fonts.get(&run.font.raw()) else {
                continue;
            };
            let base_key = glyph_key(run, 0, (0.0, 0.0), run_transform);
            let bilinear = use_bilinear_glyph(run.size, run_transform);
            for g in run.glyphs.iter() {
                let subpixel = if bilinear {
                    (0.0, 0.0)
                } else {
                    let o = run_transform * Point::new(f64::from(g.x), f64::from(g.y));
                    glyph::quantize_position(o.x, o.y).1
                };
                let key = base_key.at(g.id, subpixel);
                if glyphs.atlas.get(&key).is_some()
                    || self.anchor_scratch.pending_glyphs.contains_key(&key)
                    || !seen_cells.insert(key)
                {
                    continue;
                }
                let outline_key = key.outline_key();
                let outline = *outline_index.entry(outline_key).or_insert_with(|| {
                    let idx = outlines.len();
                    outlines.push(glyph::GlyphOutlineJob {
                        key: outline_key,
                        data: &font.data,
                        index: font.index,
                        units_per_em: font.units_per_em,
                        glyph_id: g.id,
                        size: run.size,
                        transform: run_transform,
                        coords: &run.coords,
                    });
                    idx
                });
                cells.push(glyph::GlyphCellJob {
                    key,
                    outline,
                    subpixel,
                });
            }
        }
        if cells.is_empty() {
            return Ok(());
        }
        let batch = glyph::prepare_glyph_batch(
            glyphs.atlas,
            &outlines,
            &cells,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if outlines.len() >= 16 || cells.len() >= 64 {
                self.preparation.and_then(super::PreparationPool::get)
            } else {
                None
            },
        )?;
        self.admit_glyph_batch(batch);
        Ok(())
    }

    /// Prepare all remaining missing glyphs in a single `GlyphRun` starting at
    /// `start`, deduplicating outlines and subpixel cells before rasterizing.
    #[cold]
    #[inline(never)]
    fn prepare_run_glyphs(
        &mut self,
        run: &GlyphRun,
        font: &FontData,
        base_key: glyph::GlyphKey,
        start: usize,
        origin_cull: Option<[f64; 4]>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let mut outline_index: FxHashMap<glyph::GlyphOutlineKey, usize> = FxHashMap::default();
        let mut outlines: Vec<glyph::GlyphOutlineJob<'_>> = Vec::new();
        let mut seen_cells: rustc_hash::FxHashSet<glyph::GlyphKey> =
            rustc_hash::FxHashSet::default();
        let mut cells: Vec<glyph::GlyphCellJob> = Vec::new();
        let bilinear = use_bilinear_glyph(run.size, self.transform);
        for g in &run.glyphs[start..] {
            let o = self.transform * Point::new(f64::from(g.x), f64::from(g.y));
            let ((ix, iy), subpixel) = if bilinear {
                (
                    (split_bilinear_origin(o.x).0, split_bilinear_origin(o.y).0),
                    (0.0, 0.0),
                )
            } else {
                glyph::quantize_position(o.x, o.y)
            };
            if let Some([min_x, max_x, min_y, max_y]) = origin_cull
                && (ix < min_x || ix > max_x || iy < min_y || iy > max_y)
            {
                continue;
            }
            let key = base_key.at(g.id, subpixel);
            if glyphs.atlas.get(&key).is_some()
                || self.anchor_scratch.pending_glyphs.contains_key(&key)
                || !seen_cells.insert(key)
            {
                continue;
            }
            let outline_key = key.outline_key();
            let outline = *outline_index.entry(outline_key).or_insert_with(|| {
                let idx = outlines.len();
                outlines.push(glyph::GlyphOutlineJob {
                    key: outline_key,
                    data: &font.data,
                    index: font.index,
                    units_per_em: font.units_per_em,
                    glyph_id: g.id,
                    size: run.size,
                    transform: self.transform,
                    coords: &run.coords,
                });
                idx
            });
            cells.push(glyph::GlyphCellJob {
                key,
                outline,
                subpixel,
            });
        }
        if cells.is_empty() {
            return Ok(());
        }
        let batch = glyph::prepare_glyph_batch(
            glyphs.atlas,
            &outlines,
            &cells,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if outlines.len() >= 16 || cells.len() >= 64 {
                self.preparation.and_then(super::PreparationPool::get)
            } else {
                None
            },
        )?;
        self.admit_glyph_batch(batch);
        Ok(())
    }

    /// On the first glyph cache miss while streaming a volatile layer, collect
    /// every missing glyph across the current run (from `start`) and all
    /// remaining `Command::Glyphs` in `tail` into one `prepare_glyph_batch`
    /// call so streaming never allocates a separate batch per glyph run.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        clippy::suboptimal_flops,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "match glyph_run_inner axis-aligned quantization without libm fma and use L1 strike lookup before HashMap"
    )]
    fn prepare_stream_glyphs_from(
        &mut self,
        tail: &[cherenkov::Command],
        start_glyph: usize,
        transform_stack: &[Affine],
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        const FRAC_BINS: [f32; 4] = [0.0, 0.25, 0.5, 0.75];
        let mut outline_index: FxHashMap<glyph::GlyphOutlineKey, usize> = FxHashMap::default();
        let mut outlines: Vec<glyph::GlyphOutlineJob<'_>> = Vec::new();
        let mut seen_cells: rustc_hash::FxHashSet<glyph::GlyphKey> =
            rustc_hash::FxHashSet::default();
        let mut cells: Vec<glyph::GlyphCellJob> = Vec::new();
        let mut stack = [Affine::IDENTITY; 8];
        let mut depth = transform_stack.len();
        stack[..depth].copy_from_slice(transform_stack);
        let mut cur_transform = self.transform;
        let visible = self.is_surface_pass().then(|| self.visible_rect());
        let mut glyph_cache = StreamGlyphCacheTable::new();
        for (idx, cmd) in tail.iter().enumerate() {
            match cmd {
                cherenkov::Command::BeginTransform { transform, .. } => {
                    stack[depth] = cur_transform;
                    depth += 1;
                    cur_transform *= *transform;
                    glyph_cache.clear();
                }
                cherenkov::Command::End => {
                    depth -= 1;
                    cur_transform = stack[depth];
                    glyph_cache.clear();
                }
                cherenkov::Command::Glyphs { run, .. } if !run.glyphs.is_empty() => {
                    let font_raw = run.font.raw();
                    let size_bits = run.size.to_bits();
                    let (font, base_key, strike, bilinear) = if run.coords.is_empty()
                        && let Some(hit) = glyph_cache.get(font_raw, size_bits)
                    {
                        (hit.font, hit.base_key, hit.strike, hit.bilinear)
                    } else {
                        let Some(font) = glyphs.fonts.get(&font_raw) else {
                            continue;
                        };
                        let (base_key, quad_scale) = glyph_key_and_scale(run, cur_transform);
                        let strike = glyphs.atlas.strike(&base_key);
                        let bilinear = use_bilinear_glyph(run.size, cur_transform);
                        if run.coords.is_empty() {
                            glyph_cache.insert(StreamGlyphCache {
                                font_raw,
                                size_bits,
                                font,
                                base_key,
                                strike,
                                bilinear,
                                quad_scale,
                            });
                        }
                        (font, base_key, strike, bilinear)
                    };
                    let origin_cull =
                        match Self::glyph_run_visibility(font, run, cur_transform, visible) {
                            GlyphVisibility::Culled => continue,
                            GlyphVisibility::AllVisible => None,
                            GlyphVisibility::OriginBounds(bounds) => Some(bounds),
                        };
                    let [sx, ky, kx, sy, tx, ty] = cur_transform.as_coeffs();
                    let axis_aligned = ky == 0.0 && kx == 0.0;
                    let sx4 = sx * 4.0;
                    let tx4 = tx * 4.0 + 0.5;
                    let sy4 = sy * 4.0;
                    let ty4 = ty * 4.0 + 0.5;
                    let mut last_gy = f32::NAN;
                    let mut cached_int_y = 0.0_f64;
                    let mut cached_fy_bin = 0_u8;
                    let slice = if idx == 0 {
                        &run.glyphs[start_glyph..]
                    } else {
                        &run.glyphs[..]
                    };
                    for g in slice {
                        if g.transform.is_some() {
                            self.stream_needs_retained = true;
                            return Ok(());
                        }
                        let ((ix, iy), subpixel, bin) = if axis_aligned && !bilinear {
                            let qx = (sx4 * f64::from(g.x) + tx4).floor();
                            let (ix, fx_bin) = if qx.abs() < 4.5e15 {
                                let qxi = qx as i64;
                                ((qxi >> 2) as f64, (qxi & 3) as u8)
                            } else {
                                let ix = (qx * 0.25).floor();
                                (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
                            };
                            if g.y.to_bits() != last_gy.to_bits() {
                                let qy = (sy4 * f64::from(g.y) + ty4).floor();
                                if qy.abs() < 4.5e15 {
                                    let qyi = qy as i64;
                                    cached_int_y = (qyi >> 2) as f64;
                                    cached_fy_bin = (qyi & 3) as u8;
                                } else {
                                    cached_int_y = (qy * 0.25).floor();
                                    cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                                }
                                last_gy = g.y;
                            }
                            let bin = (fx_bin << 2) | cached_fy_bin;
                            (
                                (ix, cached_int_y),
                                (
                                    FRAC_BINS[usize::from(fx_bin)],
                                    FRAC_BINS[usize::from(cached_fy_bin)],
                                ),
                                bin,
                            )
                        } else {
                            let o = cur_transform * Point::new(f64::from(g.x), f64::from(g.y));
                            if bilinear {
                                (
                                    (split_bilinear_origin(o.x).0, split_bilinear_origin(o.y).0),
                                    (0.0, 0.0),
                                    0,
                                )
                            } else {
                                let (int_pos, sub) = glyph::quantize_position(o.x, o.y);
                                let bin = (((sub.0 * 4.0) as u8) << 2) | ((sub.1 * 4.0) as u8);
                                (int_pos, sub, bin)
                            }
                        };
                        if let Some([min_x, max_x, min_y, max_y]) = origin_cull
                            && (ix < min_x || ix > max_x || iy < min_y || iy > max_y)
                        {
                            continue;
                        }
                        if let Some(s) = strike
                            && s.get(g.id, bin).is_some()
                        {
                            continue;
                        }
                        let key = base_key.at(g.id, subpixel);
                        if glyphs.atlas.get(&key).is_some()
                            || self.anchor_scratch.pending_glyphs.contains_key(&key)
                            || !seen_cells.insert(key)
                        {
                            continue;
                        }
                        let outline_key = key.outline_key();
                        let outline = *outline_index.entry(outline_key).or_insert_with(|| {
                            let i = outlines.len();
                            outlines.push(glyph::GlyphOutlineJob {
                                key: outline_key,
                                data: &font.data,
                                index: font.index,
                                units_per_em: font.units_per_em,
                                glyph_id: g.id,
                                size: run.size,
                                transform: cur_transform,
                                coords: &run.coords,
                            });
                            i
                        });
                        cells.push(glyph::GlyphCellJob {
                            key,
                            outline,
                            subpixel,
                        });
                    }
                }
                _ => {}
            }
        }
        if cells.is_empty() {
            return Ok(());
        }
        let batch = glyph::prepare_glyph_batch(
            glyphs.atlas,
            &outlines,
            &cells,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if outlines.len() >= 16 || cells.len() >= 64 {
                self.preparation.and_then(super::PreparationPool::get)
            } else {
                None
            },
        )?;
        self.admit_glyph_batch(batch);
        Ok(())
    }

    /// Appends a prepared glyph batch to `self.pending` and indexes every
    /// admitted key in `self.anchor_scratch.pending_glyphs`.
    #[cold]
    #[inline(never)]
    fn admit_glyph_batch(&mut self, batch: glyph::PreparedGlyphBatch) {
        self.glyphs += u32::try_from(batch.cells.len()).expect("pending glyph count fits u32");
        self.pending
            .reserve(batch.cells.len() + batch.outlines.len());
        self.anchor_scratch
            .pending_glyphs
            .reserve(batch.cells.len());
        for raster in batch.cells {
            let PendingRaster::Glyph { key, .. } = &raster else {
                unreachable!("glyph batch contains only glyph rasters");
            };
            let key = *key;
            let idx = u32::try_from(self.pending.len()).expect("pending count fits u32");
            self.pending.push(raster);
            self.anchor_scratch.pending_glyphs.insert(key, idx);
        }
        for (key, outline) in batch.outlines {
            self.pending
                .push(PendingRaster::GlyphOutline { key, outline });
        }
    }

    /// Reads an already-admitted glyph's cell geometry from `self.pending`.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "atlas cell dimensions fit u16"
    )]
    fn pending_glyph_entry(&self, idx: u32) -> glyph::Entry {
        let PendingRaster::Glyph {
            left, top, w, h, ..
        } = self.pending[idx as usize]
        else {
            unreachable!("pending glyph index addresses a glyph");
        };
        glyph::Entry {
            x: 0,
            y: 0,
            w: w as u16,
            h: h as u16,
            left,
            top,
        }
    }

    /// Consecutive leaves share provenance; their operation indices follow
    /// from the run's first index instead of being copied into every record.
    fn command_run(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &mut [Realization<Emission>],
        storage: &mut EmissionStorage,
        (layer, range): (LayerId, Range<usize>),
        glyphs: &GlyphContext<'_>,
    ) -> Result<(usize, bool), RenderError> {
        self.run_misses = 0;
        let first_command = self.frame.commands.len();
        let first_instance = self.frame.instances.len();
        // Hoist full-viewport unmasked rect clips out of multi-op loops so
        // leaves bypass redundant `leaf_device_bbox` + `clip_redundant_for`
        // work while preserving exact clipping semantics.
        let (i, changed) =
            if range.end - range.start > 1 && self.clip.is_some() && self.clip_covers_viewport() {
                self.command_run_unclipped(source, ops, emissions, storage, range.clone(), glyphs)?
            } else {
                self.command_run_leaves(source, ops, emissions, storage, range.clone(), glyphs)?
            };
        self.frame
            .command_sources
            .push(super::damage::CommandSource {
                commands: first_command..self.frame.commands.len(),
                instances: first_instance..self.frame.instances.len(),
                first_op: range.start,
                root: self.root_target,
                layer,
                mask_epoch: self
                    .clip
                    .and_then(|clip| clip.mask)
                    .map(|_| glyphs.live_stamp),
            });
        Ok((i, changed))
    }

    #[inline(never)]
    fn command_run_unclipped(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &mut [Realization<Emission>],
        storage: &mut EmissionStorage,
        range: Range<usize>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(usize, bool), RenderError> {
        let saved_clip = self.clip.take();
        let result = self.command_run_leaves(source, ops, emissions, storage, range, glyphs);
        self.clip = saved_clip;
        result
    }

    #[expect(
        clippy::inline_always,
        reason = "shared single-loop body inlined into command_run without Option<ClipState> stack traffic"
    )]
    #[inline(always)]
    fn command_run_leaves(
        &mut self,
        source: &cherenkov::DisplayList,
        ops: &[Op],
        emissions: &mut [Realization<Emission>],
        storage: &mut EmissionStorage,
        range: Range<usize>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(usize, bool), RenderError> {
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let mut prepared = false;
        let mut glyphs_prepared = false;
        let mut i = range.start;
        let mut changed = false;
        while i < range.end {
            let op = &ops[i];
            let cache = &mut emissions[i];
            if matches!(
                op,
                Op::BeginPicture { .. }
                    | Op::BeginClip { .. }
                    | Op::BeginIsolate { .. }
                    | Op::BeginShadow { .. }
                    | Op::End
            ) {
                break;
            }
            changed |= self.leaf((i, op), ops.get(i + 1), cache, storage, glyphs, source)?;
            i += 1;
            if self.run_misses != 0 {
                #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
                if !prepared && (self.run_misses & 1) != 0 {
                    self.prepare_paths(
                        source,
                        &ops[i..range.end],
                        &emissions[i..range.end],
                        storage,
                        glyphs,
                    )?;
                    prepared = true;
                    self.run_misses &= !1;
                }
                if !glyphs_prepared && (self.run_misses & 2) != 0 {
                    self.prepare_glyphs(
                        source,
                        &ops[i..range.end],
                        &emissions[i..range.end],
                        glyphs,
                    )?;
                    glyphs_prepared = true;
                    self.run_misses &= !2;
                }
            }
        }
        Ok((i, changed))
    }

    /// Whether `self.clip` is absent or an unmasked axis-aligned rectangle
    /// covering the entire active target `[0, width] × [0, height]`, so every
    /// pixel inside the target has analytic clip coverage identically 1.
    #[inline]
    fn clip_covers_viewport(&self) -> bool {
        let Some(clip) = self.clip else {
            return true;
        };
        clip.mask.is_none()
            && clip.aligned_rect.is_some_and(|cr| {
                cr.x0 <= 0.0
                    && cr.y0 <= 0.0
                    && cr.x1 >= f64::from(self.width)
                    && cr.y1 >= f64::from(self.height)
            })
    }

    /// Whether `self.clip` has coverage identically 1 across every pixel of
    /// `placed` inside `[0, width] × [0, height]`.
    #[inline]
    fn clip_redundant_for(&self, placed: Rect) -> bool {
        let Some(clip) = self.clip else {
            return true;
        };
        if clip.mask.is_some() {
            return false;
        }
        let Some(cr) = clip.aligned_rect else {
            return false;
        };
        let w = f64::from(self.width);
        let h = f64::from(self.height);
        (cr.x0 <= 0.0 || placed.x0 >= cr.x0 + 1.0)
            && (cr.y0 <= 0.0 || placed.y0 >= cr.y0 + 1.0)
            && (cr.x1 >= w || placed.x1 <= cr.x1 - 1.0)
            && (cr.y1 >= h || placed.y1 <= cr.y1 - 1.0)
    }

    /// Active visible rectangle in device space: the target viewport
    /// intersected with any active axis-aligned clip rectangle.
    /// Whether the currently open pass targets a surface part directly, or an
    /// unprojected, filter-free isolation scratch whose extent is bounded by
    /// `[0, width] × [0, height]` (unlike a filtered, silhouette,
    /// content-shader, or projected scratch whose apron or local coordinates
    /// may extend past the viewport).
    #[inline]
    fn is_surface_pass(&self) -> bool {
        self.frame
            .open
            .as_ref()
            .is_some_and(|o| (o.vertex_flags & OPEN_CULLABLE) != 0)
    }

    /// Whether the currently open pass targets a surface part directly.
    #[inline]
    fn is_part_pass(&self) -> bool {
        self.frame
            .open
            .as_ref()
            .is_some_and(|o| matches!(o.target, Target::Part(_)))
    }

    #[inline]
    fn is_outside_visible(&self, r: Rect) -> bool {
        let (x0, y0, x1, y1) = self.clip.and_then(|c| c.aligned_rect).map_or_else(
            || (0.0, 0.0, f64::from(self.width), f64::from(self.height)),
            |cr| {
                (
                    cr.x0.max(0.0),
                    cr.y0.max(0.0),
                    cr.x1.min(f64::from(self.width)),
                    cr.y1.min(f64::from(self.height)),
                )
            },
        );
        r.x1 <= x0 || r.x0 >= x1 || r.y1 <= y0 || r.y0 >= y1
    }

    fn visible_rect(&self) -> Rect {
        let viewport = Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height));
        self.clip
            .and_then(|c| c.aligned_rect)
            .map_or(viewport, |cr| viewport.intersect(cr))
    }

    /// Fast conservative device-space bounding box of `rect` under `aff`,
    /// avoiding 4-corner projection when `aff` is axis-aligned.
    #[inline]
    fn device_bbox_fast(aff: Affine, rect: Rect) -> Rect {
        let [sx, ky, kx, sy, tx, ty] = aff.as_coeffs();
        if ky == 0.0 && kx == 0.0 {
            let x0 = sx.mul_add(rect.x0, tx);
            let x1 = sx.mul_add(rect.x1, tx);
            let y0 = sy.mul_add(rect.y0, ty);
            let y1 = sy.mul_add(rect.y1, ty);
            Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
        } else {
            aff.transform_rect_bbox(rect)
        }
    }

    /// Conservative device-space bounding box for leaves whose quad extent is
    /// known directly from `op`, used for visibility culling and redundant-clip
    /// elimination. When `self.clip` is `None`, only `Op::Glyphs` runs this
    /// check so unclipped analytic-shape leaves avoid redundant transform work.
    #[inline]
    fn leaf_device_bbox(&mut self, op: &Op) -> Option<Rect> {
        match op {
            Op::Glyphs { local, bounds, .. } => Some(
                // Include the atlas apron and integer rounding. The active
                // target includes filter/silhouette capture expansion.
                Self::device_bbox_fast(self.transform * *local, *bounds).inflate(2.0, 2.0),
            ),
            Op::Shaped {
                local,
                ambient,
                bounds,
                extra_margin,
                ..
            } if self.clip.is_some() => {
                let margin = *extra_margin + self.margin(self.transform * *ambient);
                let b = bounds.inflate(margin, margin);
                if b.width() <= 0.0 || b.height() <= 0.0 {
                    return Some(Rect::ZERO);
                }
                Some(Self::device_bbox_fast(self.transform * *local, b).inflate(1.0, 1.0))
            }
            Op::Shadow {
                local,
                ambient,
                bounds,
                sigma_eff,
                color,
                ..
            } if self.clip.is_some() => {
                let margin =
                    shadow_margin(*sigma_eff, *color, self.margin(self.transform * *ambient));
                let b = bounds.inflate(margin, margin);
                Some(Self::device_bbox_fast(self.transform * *local, b).inflate(1.0, 1.0))
            }
            Op::Convex {
                local,
                vertices,
                count,
                ..
            } if self.clip.is_some() => {
                let bounds = super::prepared::vertices_bounds(&vertices[..usize::from(*count)]);
                Some(Self::device_bbox_fast(self.transform * *local, bounds).inflate(2.0, 2.0))
            }
            Op::Polyline {
                local,
                vertices,
                count,
                hw,
                miter_limit,
                ..
            } if self.clip.is_some() => {
                let pad = hw * miter_limit.max(std::f64::consts::SQRT_2);
                let bounds = super::prepared::vertices_bounds(&vertices[..usize::from(*count)])
                    .inflate(pad, pad);
                Some(Self::device_bbox_fast(self.transform * *local, bounds).inflate(2.0, 2.0))
            }
            _ => None,
        }
    }

    /// Retain each leaf's instances and gradient stops independently. A dirty
    /// command drops just its entries; atlas resets invalidate device addresses.
    ///
    /// A miss realizes the leaf straight into this frame, in the form the
    /// retained copy is defined in — unclipped, from an unbound image — and
    /// copies the emitted range into the cache, so each instance is built
    /// once. Unclipped, the realized range already is the composed output;
    /// under a clip the range is rolled back and the retained copy is
    /// composed under it like a hit, because draw ranges segment on the
    /// clipped instances' shader variant.
    #[expect(
        clippy::too_many_lines,
        reason = "retains, culls, clips, and records precomputed bounds for one leaf command"
    )]
    fn leaf(
        &mut self,
        indexed: (usize, &Op),
        next: Option<&Op>,
        cache: &mut Realization<Emission>,
        storage: &mut EmissionStorage,
        glyphs: &GlyphContext<'_>,
        source: &cherenkov::DisplayList,
    ) -> Result<bool, RenderError> {
        let (_, op) = indexed;
        if let Some(open) = &mut self.frame.open
            && open.color_range != super::present::ColorRange::HighDynamicRange
        {
            let range = super::content_range::of_op(op, glyphs.images);
            open.color_range = open.color_range.max(range);
        }
        let mut cover =
            if matches!(op, Op::Shadow { .. }) && (!self.layer_volatile || cache.data.is_some()) {
                self.shadow_cover(op, next)
            } else {
                None
            };
        let hit = cache.valid
            && cache.data.as_mut().is_some_and(|e| {
                e.transform == self.transform
                    && e.size.map(f32::to_bits) == [self.width, self.height].map(f32::to_bits)
                    && e.cover.map(|index| storage.covers[index]) == cover
                    && (e.live_stamp == glyphs.live_stamp || e.stale_live(glyphs.atlas, storage))
                    && self.retained_gpu_fits(e.gpu.as_deref())
            });
        // A GPU leaf whose layer only translated keeps its emission: the
        // draw is re-placed in place (water-rs/waterui#3081).
        let replaced = !hit
            && cache.valid
            && cache.data.as_mut().is_some_and(|e| {
                e.gpu.is_some()
                    && same_linear(e.transform, self.transform)
                    && e.size.map(f32::to_bits) == [self.width, self.height].map(f32::to_bits)
                    && e.cover.map(|index| storage.covers[index]) == cover
                    && (e.live_stamp == glyphs.live_stamp || e.stale_live(glyphs.atlas, storage))
                    && self.replace_gpu_leaf(op, e, storage)
            });
        cache.valid = true;
        let (changed, revision) = if hit || replaced {
            let effective_clip = if self.clip.is_none() || self.clip_covers_viewport() {
                None
            } else if let Some(placed) = self.leaf_device_bbox(op) {
                if placed.intersect(self.visible_rect()).is_zero_area() {
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.instances.len(),
                        revision: self.frame.revision,
                        bounds: super::damage::UNSET_BOUNDS,
                        first_sig: None,
                    });
                    return Ok(false);
                }
                if self.clip_redundant_for(placed) {
                    None
                } else {
                    self.clip
                }
            } else {
                self.clip
            };
            let emission = cache.data.as_mut().expect("a retained leaf has data");
            if replaced {
                emission.revision = self.frame.revision;
            }
            self.compose(emission, storage, effective_clip);
            (replaced, emission.revision)
        } else if self.clip.is_none() {
            // An unchanged retained emission has already passed visibility testing.
            if let Op::Glyphs { local, bounds, .. } = op {
                // Include the atlas apron and integer rounding. The active
                // target includes filter/silhouette capture expansion.
                let placed = Self::device_bbox_fast(self.transform * *local, *bounds);
                let visible = Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height));
                if placed.inflate(2.0, 2.0).intersect(visible).is_zero_area() {
                    if cache.data.is_some() {
                        *cache = Realization::default();
                    }
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.instances.len(),
                        revision: self.frame.revision,
                        bounds: super::damage::UNSET_BOUNDS,
                        first_sig: None,
                    });
                    return Ok(false);
                }
            } else if self.layer_volatile
                && self.is_part_pass()
                && let Op::Shadow {
                    local,
                    ambient,
                    bounds,
                    sigma_eff,
                    color,
                    ..
                } = op
            {
                let visible = Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height));
                let aa = self.margin(self.transform * *ambient);
                let upper = (3.0 * *sigma_eff).max(1.0) + aa;
                let to_device = self.transform * *local;
                let offscreen = Self::device_bbox_fast(to_device, bounds.inflate(upper, upper))
                    .intersect(visible)
                    .is_zero_area()
                    || {
                        let margin = shadow_margin(*sigma_eff, *color, aa);
                        Self::device_bbox_fast(to_device, bounds.inflate(margin, margin))
                            .intersect(visible)
                            .is_zero_area()
                    };
                if offscreen {
                    if cache.data.is_some() {
                        *cache = Realization::default();
                    }
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.instances.len(),
                        revision: self.frame.revision,
                        bounds: super::damage::UNSET_BOUNDS,
                        first_sig: None,
                    });
                    return Ok(false);
                }
            } else if self.layer_volatile
                && self.is_part_pass()
                && let Op::Shaped {
                    local,
                    ambient,
                    bounds,
                    extra_margin,
                    ..
                } = op
            {
                let margin = extra_margin + self.margin(self.transform * *ambient);
                let placed =
                    Self::device_bbox_fast(self.transform * *local, bounds.inflate(margin, margin));
                let visible = Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height));
                if placed.intersect(visible).is_zero_area() {
                    if cache.data.is_some() {
                        *cache = Realization::default();
                    }
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.instances.len(),
                        revision: self.frame.revision,
                        bounds: super::damage::UNSET_BOUNDS,
                        first_sig: None,
                    });
                    return Ok(false);
                }
            } else if self.layer_volatile
                && self.is_part_pass()
                && let Op::Convex {
                    local,
                    vertices,
                    count,
                    ..
                } = op
            {
                let raster = self.transform * *local;
                let mut min_x = f64::INFINITY;
                let mut min_y = f64::INFINITY;
                let mut max_x = f64::NEG_INFINITY;
                let mut max_y = f64::NEG_INFINITY;
                for &v in &vertices[..usize::from(*count)] {
                    let p = raster * v;
                    min_x = min_x.min(p.x);
                    min_y = min_y.min(p.y);
                    max_x = max_x.max(p.x);
                    max_y = max_y.max(p.y);
                }
                let placed = Rect::new(
                    (min_x - 1.0).floor(),
                    (min_y - 1.0).floor(),
                    (max_x + 1.0).ceil(),
                    (max_y + 1.0).ceil(),
                );
                let visible = Rect::new(0.0, 0.0, f64::from(self.width), f64::from(self.height));
                if placed.intersect(visible).is_zero_area() {
                    if cache.data.is_some() {
                        *cache = Realization::default();
                    }
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.instances.len(),
                        revision: self.frame.revision,
                        bounds: super::damage::UNSET_BOUNDS,
                        first_sig: None,
                    });
                    return Ok(false);
                }
            }
            if matches!(op, Op::Shadow { .. }) && self.layer_volatile && cache.data.is_none() {
                cover = self.shadow_cover(op, next);
            }
            self.command_bounds = super::damage::UNSET_BOUNDS;
            self.frame.instances.arm_command_first();
            self.realize_leaf(indexed, cover, cache, storage, glyphs, source)?;
            (true, self.frame.revision)
        } else {
            // Under an active clip, cull off-clip leaves (including shaped
            // fills and shadows) and strip redundant unmasked aligned rect
            // clips so enclosed leaves bypass rollback and FLAG_HAS_CLIP.
            let placed = self.leaf_device_bbox(op);
            if let Some(placed) = placed
                && placed.intersect(self.visible_rect()).is_zero_area()
            {
                *cache = Realization::default();
                self.frame.commands.push(super::damage::Command {
                    instances_end: self.frame.instances.len(),
                    revision: self.frame.revision,
                    bounds: super::damage::UNSET_BOUNDS,
                    first_sig: None,
                });
                return Ok(false);
            }
            let needs_clip = placed.map_or_else(
                || !self.clip_covers_viewport(),
                |placed| !self.clip_redundant_for(placed),
            );
            // GPU leaves retain like CPU leaves (water-rs/waterui#3081): the
            // anchor instance and its coverage draw record live on the
            // emission; the coverage entry itself survives by placement key.
            if matches!(op, Op::Shadow { .. }) && self.layer_volatile && cache.data.is_none() {
                cover = self.shadow_cover(op, next);
            }
            self.command_bounds = super::damage::UNSET_BOUNDS;
            self.frame.instances.arm_command_first();
            if needs_clip {
                self.realize_clipped_leaf(indexed, cover, cache, storage, glyphs, source)?;
            } else {
                // An unmasked aligned rect clip enclosing this leaf (or the
                // whole viewport) has coverage identically 1 across every
                // covered pixel; realize directly without rollback or
                // FLAG_HAS_CLIP. `mask_key` and `mask_pending` are already
                // `None` because `clip.mask.is_none()`.
                let saved_clip = self.clip.take();
                let result = self.realize_leaf(indexed, cover, cache, storage, glyphs, source);
                self.clip = saved_clip;
                result?;
            }
            (true, self.frame.revision)
        };
        let bounds = if hit || replaced {
            super::damage::UNSET_BOUNDS
        } else {
            self.command_bounds
        };
        let first_sig = self
            .frame
            .instances
            .take_captured_first_sig(&self.frame.stops);
        self.frame.commands.push(super::damage::Command {
            instances_end: self.frame.instances.len(),
            revision,
            bounds,
            first_sig,
        });
        Ok(changed)
    }

    fn path_visible(&self, bounds: Rect, raster: Affine) -> bool {
        let placed = raster.transform_rect_bbox(bounds).inflate(2.0, 2.0);
        !placed.intersect(self.visible_rect()).is_zero_area()
    }

    /// The automatic route's predicate (decisions R1 and R2): a path
    /// takes the GPU route when it is large and crossing-dense enough to
    /// amortize the dispatch and its own bound, `path`'s rows at `bound`,
    /// fits the device's binding limit and the per-frame cap. Otherwise
    /// the CPU sweep renders it. Both sites that route an automatic path,
    /// a fresh leaf and a re-placed retained one, decide here. It reads
    /// neither `bound.rect` nor `bound.clipped`, which [`RouteWindow`]
    /// relies on.
    fn automatic_gpu(&self, path: &path::GpuPath, bound: &path::GpuBound) -> bool {
        bound.prefers_gpu() && self.compute.is_some_and(|limit| limit.admits(path, bound))
    }

    /// Automatic-route admission including this pass's cumulative arena cap.
    fn automatic_gpu_fits(&self, path: &path::GpuPath, bound: &path::GpuBound) -> bool {
        self.automatic_gpu(path, bound) && (self.gpu_draws == 0 || self.gpu_arena_fits(bound, None))
    }

    /// Whether a retained emission's optional GPU draw fits the cumulative
    /// automatic arena cap; zero-cost fast path before the second GPU draw.
    #[inline]
    fn retained_gpu_fits(&self, draw: Option<&glyph::GpuDraw>) -> bool {
        self.gpu_draws == 0 || draw.is_none_or(|draw| self.retained_gpu_fits_cold(draw))
    }

    #[cold]
    #[inline(never)]
    fn retained_gpu_fits_cold(&self, draw: &glyph::GpuDraw) -> bool {
        self.coverage_route != path::CoverageRoute::Automatic
            || self.gpu_arena_fits(&draw.path.bound, Some(draw.key))
    }

    /// Whether admitting a GPU coverage block at `bound` (with optional known
    /// `key`) stays within this pass's cumulative device arena limit.
    ///
    /// Lazily seeds from the first queued draw on draw #2, then checks in O(1)
    /// and only deduplicates keys in `self.pending` when the conservative sum
    /// would cross the limit (water-rs/waterui#5450).
    #[cold]
    #[inline(never)]
    fn gpu_arena_fits(&self, bound: &path::GpuBound, key: Option<path::CoverageKey>) -> bool {
        if self.coverage_route != path::CoverageRoute::Automatic {
            return true;
        }
        let limit = self.compute.map_or(0, |limit| limit.words() * 4);
        let needed = super::gpu_cov::block_bytes(bound);
        if self.gpu_arena_bytes != 0 && self.gpu_arena_bytes.saturating_add(needed) <= limit {
            return true;
        }
        let mut seen = FxHashSet::default();
        let mut unique_bytes = 0_u64;
        for raster in &self.pending {
            let PendingRaster::GpuPath { draw, .. } = raster else {
                continue;
            };
            if key == Some(draw.key) {
                return true;
            }
            if seen.insert(draw.key) {
                unique_bytes =
                    unique_bytes.saturating_add(super::gpu_cov::block_bytes(&draw.path.bound));
            }
        }
        unique_bytes.saturating_add(needed) <= limit
    }

    #[cold]
    #[inline(never)]
    fn record_gpu_arena_cold(&mut self, draw: &glyph::GpuDraw) {
        if self.gpu_arena_bytes == 0 {
            self.gpu_arena_bytes = self
                .pending
                .iter()
                .filter_map(|raster| match raster {
                    PendingRaster::GpuPath { draw, .. } => {
                        Some(super::gpu_cov::block_bytes(&draw.path.bound))
                    }
                    _ => None,
                })
                .fold(0_u64, u64::saturating_add);
        }
        self.gpu_arena_bytes = self
            .gpu_arena_bytes
            .saturating_add(super::gpu_cov::block_bytes(&draw.path.bound));
    }

    fn prepare_automatic_gpu(
        outline: OutlineRef<'_>,
        paint: &ResolvedPaint,
        content: u64,
        prep_linear: [f64; 4],
        prep_scale: f64,
        tolerance: f64,
        surface: (f64, f64),
    ) -> Result<PreparedGpu, RenderError> {
        let linear_affine = Affine::new([
            prep_linear[0],
            prep_linear[1],
            prep_linear[2],
            prep_linear[3],
            0.0,
            0.0,
        ]);
        // On high-resolution surfaces (>= 2M pixels), build the row-slicing
        // profile so `GpuCoverage::draw_miss` can slice large misses into
        // bounded scratch bands instead of baking tens of MiB into peak memory.
        let need_profile = surface.0 * surface.1 >= 2_000_000.0;
        match outline {
            OutlineRef::Stroke { shape, stroke } if !matches!(paint, ResolvedPaint::Shader(_)) => {
                Ok(PreparedGpu {
                    content,
                    prep_linear,
                    prep_scale,
                    local_bounds: None,
                    path: if need_profile {
                        path::stroke::prepare(shape, stroke, linear_affine, tolerance, surface)?
                    } else {
                        path::stroke::prepare_automatic(
                            shape,
                            stroke,
                            linear_affine,
                            tolerance,
                            surface,
                        )?
                    },
                })
            }
            OutlineRef::Fill { elements, .. } => Ok(PreparedGpu {
                content,
                prep_linear,
                prep_scale,
                local_bounds: matches!(paint, ResolvedPaint::Shader(_)).then(|| outline.bounds()),
                path: if need_profile {
                    path::prepare_gpu(elements, linear_affine, surface)
                } else {
                    path::prepare_gpu_automatic(elements, linear_affine, surface)
                },
            }),
            OutlineRef::Stroke { .. } => {
                let local_path = outline.build(tolerance);
                Ok(PreparedGpu {
                    content,
                    prep_linear,
                    prep_scale,
                    local_bounds: Some(kurbo::Shape::bounding_box(&local_path)),
                    path: if need_profile {
                        path::prepare_gpu(local_path.elements(), linear_affine, surface)
                    } else {
                        path::prepare_gpu_automatic(local_path.elements(), linear_affine, surface)
                    },
                })
            }
        }
    }

    /// Select and emit frame-local coverage before CPU realization retention.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface sizes fit u32"
    )]
    #[inline(never)]
    fn automatic_gpu_leaf(
        &mut self,
        op: &Op,
        source: &cherenkov::DisplayList,
        cached: &mut FxHashMap<usize, PreparedGpu>,
        index: usize,
    ) -> Result<bool, RenderError> {
        let Op::Path {
            local,
            rule,
            outline,
            paint,
            complexity,
            ..
        } = op
        else {
            return Ok(false);
        };
        let outline = outline.get(source);
        let raster = self.transform * *local;
        if !outline.gpu_candidate(*complexity, raster) {
            return Ok(false);
        }
        let content = outline.gpu_content();
        let [a, b, c, d, tx, ty] = raster.as_coeffs();
        let linear = [a, b, c, d];
        let scale = raster.spectral_norm();
        let needs_bounds = matches!(paint, ResolvedPaint::Shader(_));
        let alpha = if let Some(alpha) = cached
            .get(&index)
            .and_then(|entry| entry.scale_match(content, linear, scale, needs_bounds))
        {
            alpha
        } else {
            if !self.path_visible(outline.bounds(), raster) {
                return Ok(true);
            }
            let prep_scale = prepared_scale_ceiling(scale);
            let (prep_linear, alpha) = if scale > 0.0 && prep_scale > scale {
                let ratio = prep_scale / scale;
                (linear.map(|v| v * ratio), scale / prep_scale)
            } else {
                (linear, 1.0)
            };
            let tolerance = path::FLATTEN / prep_scale.max(1e-12);
            let surface = (f64::from(self.width), f64::from(self.height));
            let prepared = Self::prepare_automatic_gpu(
                outline,
                paint,
                content,
                prep_linear,
                prep_scale,
                tolerance,
                surface,
            )?;
            cached.insert(index, prepared);
            alpha
        };
        let geometry = &cached.get(&index).expect("prepared GPU geometry").path;
        if geometry.bound.segments < path::GPU_ROUTE_MIN_ELEMENTS {
            return Ok(false);
        }
        let prepared = geometry.placed_scaled(
            alpha,
            Vec2::new(tx, ty),
            (f64::from(self.width), f64::from(self.height)),
        );
        if prepared.bound.empty {
            return Ok(true);
        }
        if !self.automatic_gpu_fits(&prepared, &prepared.bound) {
            return Ok(false);
        }
        let shader_data = match paint {
            ResolvedPaint::Shader(shader) => Some(
                self.shader_paint(
                    shader,
                    cached
                        .get(&index)
                        .expect("prepared GPU geometry")
                        .local_bounds
                        .expect("a shader-painted GPU path keeps its local bounds"),
                    raster,
                )?,
            ),
            _ => None,
        };
        self.set_image(None);
        let transform = self.transform;
        self.transform = raster;
        self.emit_gpu_path(
            *rule,
            content,
            prepared,
            paint,
            shader_data.as_ref(),
            (self.width as u32, self.height as u32),
        );
        self.transform = transform;
        Ok(true)
    }

    /// Clipped misses need a rollback because clipping can change draw variants.
    /// Only the appended instances, stops, and coverage records are temporary.
    fn realize_clipped_leaf(
        &mut self,
        indexed: (usize, &Op),
        cover: Option<Cover>,
        cache: &mut Realization<Emission>,
        storage: &mut EmissionStorage,
        glyphs: &GlyphContext<'_>,
        source: &cherenkov::DisplayList,
    ) -> Result<(), RenderError> {
        debug_assert!(!self.frame.compact_glyphs.is_active());
        self.set_image(None);
        let checkpoint = self
            .frame
            .open
            .as_ref()
            .expect("a leaf lowers into an open pass")
            .checkpoint();
        let first_instance = self.frame.instances.len();
        let first_stop = self.frame.stops.len();
        let first_tier = self.frame.tier_scratch.len();
        let first_patch = self.cell_patches.len();
        let first_pending = self.pending.len();
        let clip = self.clip;
        let saved_volatile = self.layer_volatile;
        self.layer_volatile = false;
        self.set_clip(None);
        let result = self.realize_leaf(indexed, cover, cache, storage, glyphs, source);
        self.layer_volatile = saved_volatile;
        self.set_clip(clip);
        result?;
        // set_clip restored the mask. Drop the temporary image binding without
        // ending a segment: compose will bind the cached image with the clip.
        let open = self
            .frame
            .open
            .as_mut()
            .expect("a leaf cannot close its pass");
        open.image = None;
        open.rewind(&checkpoint);
        self.frame.instances.truncate(first_instance);
        self.frame.stops.truncate(first_stop);
        self.frame.tier_scratch.truncate(first_tier);
        self.clip_stop = None;
        self.cell_patches.truncate(first_patch);
        // A GPU draw's pending record is only meaningful with the draw
        // range that rolled back with it; every other pending raster is
        // content the CPU route still needs placed (#3081).
        if Self::leaf_gpu_draw(&self.pending[first_pending..]).is_some()
            && let Some(PendingRaster::GpuPath { draw, .. }) = self.pending.pop()
        {
            self.gpu_draws = self.gpu_draws.saturating_sub(1);
            self.gpu_arena_bytes = self
                .gpu_arena_bytes
                .saturating_sub(super::gpu_cov::block_bytes(&draw.path.bound));
        }
        self.compose(
            cache.data.as_ref().expect("realized leaf has data"),
            storage,
            self.clip,
        );
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "retains both uniform-template and heterogeneous multi-piece leaf emissions in one pass"
    )]
    fn realize_leaf(
        &mut self,
        indexed: (usize, &Op),
        cover: Option<Cover>,
        cache: &mut Realization<Emission>,
        storage: &mut EmissionStorage,
        glyphs: &GlyphContext<'_>,
        source: &cherenkov::DisplayList,
    ) -> Result<(), RenderError> {
        let (index, op) = indexed;
        debug_assert!(self.clip.is_none());
        debug_assert!(!self.frame.compact_glyphs.is_active());
        self.set_image(None);
        let first_instance = self.frame.instances.len();
        let first_stop = self.frame.stops.len();
        let first_epatch = self.emission_patches.len();
        let first_pending = self.pending.len();
        // `realize` composes path and glyph ops' local transforms into
        // `self.transform`; the leaf's placement is restored with the clip.
        let transform = self.transform;
        // Single-subpath opaque straight polylines beyond the inline 8-vertex
        // `Op::Polyline` threshold stream directly into `KIND_CONVEX` pieces,
        // avoiding CPU stroke preparation and the GPU compute coverage arena.
        // Other automatic-route GPU candidates emit through the coverage path
        // instead of CPU realization (#3081).
        let emitted_path = if let Op::Path { complexity, .. } = op
            && self.coverage_route == path::CoverageRoute::Automatic
        {
            (complexity.straight_polyline_candidate(MAX_ANALYTIC_POLYLINE_ELEMENTS)
                && self.try_emit_long_opaque_polyline(op, source))
                || (self.compute.is_some()
                    && self.automatic_gpu_leaf(op, source, &mut storage.gpu_paths, index)?)
        } else {
            false
        };
        let realized = if emitted_path {
            Ok(None)
        } else {
            self.realize(op, cover, glyphs, source, &mut storage.geometry)
        };
        self.transform = transform;
        let geometry = realized?;
        if self.layer_volatile {
            let pure_analytic = matches!(
                op,
                Op::Shaped { .. } | Op::Shadow { .. } | Op::Convex { .. }
            ) || (emitted_path && first_pending == self.pending.len())
                || (matches!(op, Op::Polyline { .. })
                    && self
                        .frame
                        .instances
                        .peek_first_kind(first_instance)
                        .is_none_or(|kind| matches!(kind, KIND_CONVEX | KIND_POLYLINE)));
            let volatile_atlas = matches!(op, Op::Glyphs { .. } | Op::Path { .. });
            if (pure_analytic || volatile_atlas)
                && geometry.is_none()
                && (!emitted_path || first_pending == self.pending.len())
                && first_stop == self.frame.stops.len()
                && self.frame.open.as_ref().is_none_or(|o| o.image.is_none())
            {
                // This leaf is not retained (`cache.data = None`), so drop any
                // retained-emission patches recorded for it while keeping
                // `cell_patches` and `pending` intact for this frame.
                self.emission_patches.truncate(first_epatch);
                if (volatile_atlas || matches!(op, Op::Shadow { .. }))
                    && self.frame.instances.len() > first_instance
                {
                    self.has_volatile_glyphs = true;
                }
                cache.data = None;
                return Ok(());
            }
        }
        let emitted = &self.frame.instances[first_instance..];
        let stop_base = u32::try_from(first_stop).expect("stop count fits u32");
        let instance_base = u32::try_from(first_instance).expect("instance count fits u32");
        let retained_instance = storage.instances.len();
        let retained_full = storage.full_instances.len();
        let retained_stop = storage.stops.len();
        let heterogeneous =
            emitted.len() > 1 && emitted.iter().any(|inst| inst.meta[0] == KIND_CONVEX);
        let template = if emitted.is_empty() {
            NO_TEMPLATE
        } else {
            let idx = storage.templates.len();
            storage.templates.push(InstanceTemplate::new(
                emitted
                    .iter()
                    .find(|inst| !matches!(inst.meta[0], KIND_SPAN | KIND_REGION))
                    .or_else(|| emitted.first())
                    .unwrap_or(&Instance::new(0)),
                stop_base,
            ));
            idx
        };
        if heterogeneous {
            storage.full_instances.extend(emitted.iter().map(|inst| {
                let retained = RetainedConvex {
                    bounds: inst.bounds,
                    shape: inst.shape,
                    inner: inst.inner,
                    uv: [inst.uv[0], inst.uv[1]],
                    first_stop: inst.meta[2].saturating_sub(stop_base),
                };
                #[cfg(debug_assertions)]
                {
                    let restored = retained.restore(&storage.templates[template], stop_base);
                    let mut expected = *inst;
                    if inst.meta[2] < stop_base {
                        expected.meta[2] = stop_base;
                    }
                    debug_assert_eq!(bytemuck::bytes_of(&restored), bytemuck::bytes_of(&expected));
                }
                retained
            }));
        } else {
            storage.instances.extend(emitted.iter().map(|inst| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "instance kinds fit u8 and bilinear subpixel offsets are quantized to k/256 in [0, 255/256]"
                )]
                let retained = RetainedInstance {
                    bounds: inst.bounds,
                    uv: [inst.uv[0], inst.uv[1]],
                    kind_byte: inst.meta[0] as u8,
                    glyph_sub: if inst.meta[0] == KIND_GLYPH {
                        [
                            (inst.shape.half[0] * 256.0) as u8,
                            (inst.shape.half[1] * 256.0) as u8,
                        ]
                    } else {
                        [0, 0]
                    },
                    first_stop: if inst.meta[0] == KIND_REGION {
                        inst.meta[2]
                    } else {
                        inst.meta[2].saturating_sub(stop_base)
                    },
                };
                // Keep this invariant checked as new leaf emitters are added. Stop
                // indices without gradients are unused but preserve their input too.
                #[cfg(debug_assertions)]
                {
                    let restored = retained.restore(&storage.templates[template], stop_base);
                    let mut expected = *inst;
                    if inst.meta[0] != KIND_REGION && inst.meta[2] < stop_base {
                        expected.meta[2] = stop_base;
                    }
                    debug_assert_eq!(bytemuck::bytes_of(&restored), bytemuck::bytes_of(&expected));
                }
                retained
            }));
        }
        storage
            .stops
            .extend_from_slice(&self.frame.stops[first_stop..]);
        // A GPU leaf's retained draw record re-joins — or regenerates —
        // its coverage entry on every recompose (#3081).
        let gpu = Self::leaf_gpu_draw(&self.pending[first_pending..]).map(Arc::clone);
        cache.data = Some(Emission {
            revision: self.frame.revision,
            gpu,
            gpu_route: None,
            pending_cells: PendingCells::new(
                instance_base,
                first_epatch..self.emission_patches.len(),
            ),
            // `refs` pairs are derived at apply — deferred, so the
            // leaf check's stamp compare needs nothing extra for a
            // pending emission to hit inside its own frame, and a
            // leftover can never claim liveness in a later one (#119).
            refs: DEFERRED_REFS,
            live_stamp: glyphs.live_stamp,
            template,
            cover: cover.map(|cover| {
                storage.covers.push(cover);
                storage.covers.len() - 1
            }),
            transform,
            size: [self.width, self.height],
            geometry,
            instances: retained_instance..storage.instances.len(),
            full_instances: retained_full..storage.full_instances.len(),
            stops: retained_stop..storage.stops.len(),
            image: self
                .frame
                .open
                .as_ref()
                .expect("a leaf lowers into an open pass")
                .image
                .clone(),
        });
        Ok(())
    }

    /// A leaf's GPU draw record among the pending rasters it pushed.
    /// Only a path leaf draws on the GPU, through `push_gpu_draw`, which
    /// pushes its one record as the path's final pending raster — so it
    /// is the last one, and a leaf's lowering costs one tail check, not
    /// a scan of everything it queued (#3081).
    fn leaf_gpu_draw(pushed: &[PendingRaster]) -> Option<&Arc<glyph::GpuDraw>> {
        let (last, earlier) = pushed.split_last()?;
        debug_assert!(
            !earlier
                .iter()
                .any(|pending| matches!(pending, PendingRaster::GpuPath { .. })),
            "a leaf's GPU draw is the last pending raster it pushes"
        );
        match last {
            PendingRaster::GpuPath { draw, .. } => Some(draw),
            _ => None,
        }
    }

    #[cold]
    #[inline(never)]
    fn compose_full_instances(
        &mut self,
        range: Range<usize>,
        template_idx: usize,
        offset: u32,
        storage: &EmissionStorage,
        clip: Option<DeviceClip>,
    ) {
        let full = &storage.full_instances[range];
        let Some(first_piece) = full.first() else {
            return;
        };
        let mut template = first_piece.restore(&storage.templates[template_idx], offset);
        self.apply_clip(&mut template, clip);
        self.set_variant(&template);
        self.record_instance_kind(&template);
        let first = self.frame.instances.len();
        check_instance_bound(first + full.len());
        let mut has_outset = false;
        let mut has_poly = false;
        let mut has_general_shape = false;
        self.frame.instances.extend(full.iter().map(|piece| {
            let mut inst = template;
            inst.bounds = piece.bounds;
            inst.shape = piece.shape;
            inst.inner = piece.inner;
            inst.uv[0] = piece.uv[0];
            inst.uv[1] = piece.uv[1];
            inst.meta[2] = piece.first_stop + offset;
            if inst.meta[0] == KIND_FILL
                && (inst.shape.radii.iter().any(|&r| r != 0.0)
                    || inst.affine[1] != 0.0
                    || inst.affine[2] != 0.0)
            {
                has_general_shape = true;
            }
            if piece.uv[0] > 4.0 {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "u16 bitmask"
                )]
                let flags = piece.uv[1] as u32;
                if (flags & 1) != 0 {
                    has_poly = true;
                }
                if (flags & 1024) != 0 {
                    has_outset = true;
                }
            }
            inst
        }));
        if let Some(open) = &mut self.frame.open {
            if has_outset {
                open.vertex_flags |= PASS_OUTSET_HULL;
            }
            if has_poly {
                open.vertex_flags |= PASS_OPAQUE_POLYGON;
            }
            if has_general_shape {
                open.vertex_flags |= PASS_GENERAL_SHAPE;
            }
        }
        if let Some(pending) = self.mask_pending {
            self.mask_patches.extend(
                (first..self.frame.instances.len())
                    .map(|i| (u32::try_from(i).expect("instance count fits u32"), pending)),
            );
        }
    }

    /// Emits a retained leaf's instances and stops into this frame under
    /// `clip`, rebasing its stop and pending-cell indices.
    #[expect(
        clippy::float_cmp,
        reason = "exact unit-opacity test avoids libm fmaf on non-FMA targets"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "write-only direct-upload retained emission replay with optional first-instance signature capture"
    )]
    fn compose(
        &mut self,
        emission: &Emission,
        storage: &EmissionStorage,
        clip: Option<DeviceClip>,
    ) {
        let offset = u32::try_from(self.frame.stops.len()).expect("stop count fits u32");
        self.frame
            .stops
            .extend_from_slice(&storage.stops[emission.stops.clone()]);
        self.set_image(emission.image.clone());
        let instance_base = instance_index(self.frame.instances.len());
        if !emission.full_instances.is_empty() {
            self.compose_full_instances(
                emission.full_instances.clone(),
                emission.template,
                offset,
                storage,
                clip,
            );
        }
        let retained = &storage.instances[emission.instances.clone()];
        if let Some(first) = retained.first() {
            // The boundary geometry selects the batch's shader: its full
            // interior spans use that same module, never the reverse.
            let stored_template = &storage.templates[emission.template];
            let mut template = first.restore(stored_template, offset);
            template.meta[0] = stored_template.kind;
            self.apply_clip(&mut template, clip);
            self.set_variant(&template);
            if let Some(gpu) = &emission.gpu {
                // The retained anchor re-enters the frame under the
                // current clip and the draw re-joins its coverage entry
                // — or regenerates it after an eviction (#3081).
                self.push_gpu_draw(&template, Arc::clone(gpu));
            } else {
                self.record_instance_kind(&template);
                let first = self.frame.instances.len();
                let count = retained.len();
                check_instance_bound(first + count);
                let want_first = self.frame.instances.is_capturing_first();
                self.frame.instances.reserve(count);
                let dst_ptr = self.frame.instances.spare_ptr();
                let mut has_interior = false;
                let mut first_sig: Option<std::num::NonZeroU64> = None;
                let mut first_kind = 0_u32;
                for (idx, source) in retained.iter().enumerate() {
                    let kind = source.kind();
                    if matches!(kind, KIND_SPAN | KIND_REGION) {
                        has_interior = true;
                    }
                    let meta2 = source.first_stop + if kind == KIND_REGION { 0 } else { offset };
                    debug_assert!(
                        kind == stored_template.kind || matches!(kind, KIND_SPAN | KIND_REGION),
                        "a retained leaf has one boundary geometry and optional interior spans or regions"
                    );
                    if want_first && idx == 0 {
                        let mut first_inst = template;
                        first_inst.bounds = source.bounds;
                        first_inst.uv[..2].copy_from_slice(&source.uv);
                        first_inst.meta[0] = kind;
                        if source.glyph_sub != [0, 0] {
                            first_inst.shape.half = source.sub_offset();
                        }
                        first_inst.meta[2] = meta2;
                        first_kind = kind;
                        if first_inst.meta[3] & (FLAG_HAS_CLIP << 24) == 0 {
                            first_sig = Some(super::damage::instance_signature(
                                &first_inst,
                                &self.frame.stops,
                            ));
                        }
                        // SAFETY: `reserve(count)` guaranteed `idx < spare capacity`.
                        unsafe {
                            dst_ptr.add(idx).write(first_inst);
                        }
                    } else {
                        // SAFETY: `reserve(count)` guaranteed `idx < spare capacity`;
                        // write `template` directly and overwrite only per-piece fields
                        // without reading back from write-combined GPU memory.
                        unsafe {
                            let slot = dst_ptr.add(idx);
                            std::ptr::copy_nonoverlapping(&raw const template, slot, 1);
                            std::ptr::addr_of_mut!((*slot).bounds).write(source.bounds);
                            std::ptr::addr_of_mut!((*slot).uv[0]).write(source.uv[0]);
                            std::ptr::addr_of_mut!((*slot).uv[1]).write(source.uv[1]);
                            std::ptr::addr_of_mut!((*slot).meta[0]).write(kind);
                            if source.glyph_sub != [0, 0] {
                                std::ptr::addr_of_mut!((*slot).shape.half)
                                    .write(source.sub_offset());
                            }
                            std::ptr::addr_of_mut!((*slot).meta[2]).write(meta2);
                        }
                    }
                }
                // SAFETY: `dst_ptr[..count]` was initialized in-bounds above.
                unsafe {
                    self.frame.instances.set_len(first + count);
                }
                if want_first && count > 0 {
                    self.frame
                        .instances
                        .record_first_sig_if_armed(first_sig, first_kind);
                }
                if has_interior
                    && let Some(open) = &mut self.frame.open
                    && template.meta[1] == PAINT_SOLID
                    && template.color[3] * template.params[1] == 1.0
                {
                    open.has_opaque_interior = true;
                    open.vertex_flags |= OPEN_HAS_OPAQUE_SPAN;
                }
                if let Some(pending) = self.mask_pending {
                    self.mask_patches
                        .extend((first..self.frame.instances.len()).map(|i| {
                            (u32::try_from(i).expect("instance count fits u32"), pending)
                        }));
                }
            }
        }
        // The producing leaf's frame patches may be gone — rollbacks
        // truncate `cell_patches` — so recomposes re-emit them from
        // `emission_patches`, rebased onto the new instance slots.
        if !emission.pending_cells_empty() {
            for i in emission.pending_cells() {
                let (inst, pending, cell) = self.emission_patches[i];
                let inst = inst
                    .wrapping_sub(emission.cell_inst_base())
                    .wrapping_add(instance_base);
                self.cell_patches.push((inst, pending, cell));
            }
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "let leaf emitters eliminate unused paint fields instead of copying the full payload"
    )]
    #[inline(always)]
    fn resolved_paint(&mut self, paint: &ResolvedPaint) -> PaintData {
        let offset = u32::try_from(self.frame.stops.len()).expect("stop count fits u32");
        let data = match paint {
            ResolvedPaint::Shader(_) => unreachable!("shader paint needs draw bounds"),
            ResolvedPaint::Solid(color) => PaintData {
                kind: PAINT_SOLID,
                color: *color,
                first_stop: offset,
                ..PaintData::default()
            },
            ResolvedPaint::Resources(resources) => {
                let (data, stops) = resources.as_ref();
                let mut data = *data;
                data.first_stop += offset;
                self.frame.stops.extend_from_slice(stops);
                data
            }
        };
        self.set_image(data.image.map(ImageSource::Registered));
        data
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded texture extents"
    )]
    #[cold]
    #[inline(never)]
    fn shader_paint(
        &mut self,
        paint: &super::prepared::ResolvedShader,
        bounds: Rect,
        transform: Affine,
    ) -> Result<PaintData, RenderError> {
        let device = transform.transform_rect_bbox(bounds);
        if ![
            device.width(),
            device.height(),
            bounds.width(),
            bounds.height(),
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return Err(RenderError::Render(
                "shader paint requires finite bounds".into(),
            ));
        }
        let size = (
            device.width().ceil().max(1.0) as u32,
            device.height().ceil().max(1.0) as u32,
        );
        let key = std::sync::Arc::new(super::paint::Key {
            shader: paint.source.shader.raw(),
            uniforms: paint.source.uniforms.iter().map(|v| v.to_bits()).collect(),
            size,
        });
        // Collapsed axes sample their center. Coverage still comes from the
        // ordinary shape/path lowering, including zero-area geometry.
        let x = if bounds.width() == 0.0 {
            0.0
        } else {
            f64::from(size.0) / bounds.width()
        };
        let y = if bounds.height() == 0.0 {
            0.0
        } else {
            f64::from(size.1) / bounds.height()
        };
        let offset_x = if bounds.width() == 0.0 {
            0.5
        } else {
            -bounds.x0 * x
        };
        let offset_y = if bounds.height() == 0.0 {
            0.5
        } else {
            -bounds.y0 * y
        };
        let [xx, yx, xy, yy, tx, ty] =
            (Affine::new([x, 0.0, 0.0, y, offset_x, offset_y]) * paint.sampling).as_coeffs();
        let data = PaintData {
            kind: super::instance::PAINT_IMAGE,
            grad: [f32_f64(xx), f32_f64(yx), f32_f64(xy), f32_f64(yy)],
            grad2: [
                f32_f64(tx),
                f32_f64(ty),
                f32_f64(f64::from(size.0)),
                f32_f64(f64::from(size.1)),
            ],
            packed: super::instance::EXTEND_PAD | (super::instance::EXTEND_PAD << 4) | (1 << 8),
            ..PaintData::default()
        };
        self.set_image(Some(ImageSource::Shader(key)));
        Ok(data)
    }

    #[inline]
    fn shaped_paint(
        &mut self,
        paint: &ResolvedPaint,
        bounds: Rect,
        local: Affine,
        extra_margin: f64,
    ) -> Result<PaintData, RenderError> {
        if let ResolvedPaint::Shader(shader) = paint {
            self.shader_paint(
                shader,
                bounds.inflate(extra_margin, extra_margin),
                self.transform * local,
            )
        } else {
            Ok(self.resolved_paint(paint))
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "preserve dev inlining of common leaf realization as capabilities grow"
    )]
    #[inline(always)]
    /// Realize `op` into the frame. Returns the leaf's retained-geometry
    /// digest for a CPU-route path draw — the emission carries it for
    /// the next reconciliation to mark; other leaves and GPU-route
    /// paths return `None`.
    #[expect(
        clippy::too_many_lines,
        reason = "single flat dispatch across every prepared Op variant"
    )]
    fn realize(
        &mut self,
        op: &Op,
        cover: Option<Cover>,
        glyphs: &GlyphContext<'_>,
        source: &cherenkov::DisplayList,
        geometry: &mut GeometryCache,
    ) -> Result<Option<NonZeroU64>, RenderError> {
        match op {
            Op::Shaped {
                kind,
                local,
                ambient,
                shape,
                inner,
                bounds,
                extra_margin,
                paint,
                param_x,
                flags,
            } => self.shaped(
                &ShapedGeometry {
                    kind: *kind,
                    local: *local,
                    ambient: *ambient,
                    shape: *shape,
                    inner: *inner,
                    bounds: *bounds,
                    extra_margin: *extra_margin,
                    param_x: *param_x,
                    flags: *flags,
                },
                |this| this.shaped_paint(paint, *bounds, *local, *extra_margin),
            )?,
            Op::Shadow {
                local,
                ambient,
                shape,
                bounds,
                sigma_eff,
                color,
            } => {
                let margin =
                    shadow_margin(*sigma_eff, *color, self.margin(self.transform * *ambient));
                let b = bounds.inflate(margin, margin);
                let to_device = self.transform * *local;
                let device_b = Self::device_bbox_fast(to_device, b);
                if self.is_surface_pass() && self.is_outside_visible(device_b) {
                    return Ok(None);
                }
                if self.clip.is_none() {
                    self.command_bounds = [
                        f32_f64(device_b.x0),
                        f32_f64(device_b.y0),
                        f32_f64(device_b.x1),
                        f32_f64(device_b.y1),
                    ];
                }
                self.emit_shadow(
                    to_device, *shape, b, *sigma_eff, *color, cover, glyphs, false,
                );
            }
            Op::Convex {
                local,
                vertices,
                count,
                concave_notch,
                rule,
                paint,
            } => {
                return self.emit_convex(
                    *local,
                    vertices,
                    *count,
                    *concave_notch,
                    *rule,
                    paint,
                    glyphs,
                    geometry,
                );
            }
            Op::Polyline {
                local,
                vertices,
                count,
                closed,
                hw,
                miter_limit,
                start_cap,
                end_cap,
                join,
                paint,
            } => {
                return self.emit_polyline(
                    *local,
                    vertices,
                    *count,
                    *closed,
                    *hw,
                    *miter_limit,
                    *start_cap,
                    *end_cap,
                    *join,
                    paint,
                    glyphs,
                    geometry,
                );
            }
            Op::Path {
                local,
                rule,
                outline,
                paint,
                ..
            } => {
                self.transform *= *local;
                return match outline.get(source) {
                    OutlineRef::Fill { elements, content } => self.path(
                        content,
                        *rule,
                        (
                            || BezPath::from_vec(elements.to_vec()),
                            || OutlineRef::Fill { elements, content }.bounds(),
                        ),
                        paint,
                        glyphs,
                        geometry,
                    ),
                    outline @ OutlineRef::Stroke { shape, stroke } => {
                        let tolerance = path::FLATTEN / self.transform.spectral_norm().max(1e-12);
                        if self.compute.is_some()
                            && self.coverage_route == path::CoverageRoute::Gpu
                            && !matches!(paint, ResolvedPaint::Shader(_))
                        {
                            return self
                                .stroke_gpu(*rule, shape, stroke, paint, tolerance)
                                .map(|()| None);
                        }
                        self.path(
                            outline.content(tolerance),
                            *rule,
                            (|| outline.build(tolerance), || outline.bounds()),
                            paint,
                            glyphs,
                            geometry,
                        )
                    }
                };
            }
            Op::Glyphs {
                local, run, paint, ..
            } => {
                self.transform *= *local;
                self.glyph_run(run.get(source), paint, glyphs)?;
            }
            Op::BitmapGlyph {
                local,
                font,
                glyph,
                size,
            } => self.bitmap_glyph(*local, *font, *glyph, *size, glyphs)?,
            _ => unreachable!("scope is composed, never realized as a leaf"),
        }
        Ok(None)
    }

    /// Emits an analytic convex polygon (`KIND_CONVEX`) with `3..=6` vertices,
    /// bypassing CPU rasterization and atlas cell allocation completely.
    /// Falls back to `self.path` when an explicit coverage route (`Gpu`/`Sweep`)
    /// is forced for differential route testing.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the unpacked Op::Convex fields without allocating"
    )]
    fn emit_convex(
        &mut self,
        local: Affine,
        vertices: &[Point; 8],
        count: u8,
        concave_notch: bool,
        rule: FillRule,
        paint: &ResolvedPaint,
        glyphs: &GlyphContext<'_>,
        geometry: &mut GeometryCache,
    ) -> Result<Option<NonZeroU64>, RenderError> {
        let n = usize::from(count);
        let raster = self.transform * local;
        if self.coverage_route != path::CoverageRoute::Automatic {
            self.transform = raster;
            let mut bez = BezPath::with_capacity(n + 1);
            bez.move_to(vertices[0]);
            for &p in &vertices[1..n] {
                bez.line_to(p);
            }
            bez.close_path();
            let tag = match rule {
                FillRule::NonZero => 0,
                FillRule::EvenOdd => 1,
            };
            let content = path::hash_elements(bez.elements(), tag);
            let local_bounds = super::prepared::vertices_bounds(&vertices[..n]);
            return self.path(
                content,
                rule,
                (|| bez, || local_bounds),
                paint,
                glyphs,
                geometry,
            );
        }
        self.emit_convex_analytic(local, vertices, count, concave_notch, paint)?;
        Ok(None)
    }

    /// Pure analytic emission of a `3..=8`-vertex convex (or single-reflex
    /// concave) polygon under `CoverageRoute::Automatic` with no atlas or
    /// geometry cache access.
    #[expect(
        clippy::too_many_lines,
        reason = "emits both convex polygons and single-reflex concave triangle fans"
    )]
    fn emit_convex_analytic(
        &mut self,
        local: Affine,
        vertices: &[Point; 8],
        count: u8,
        concave_notch: bool,
        paint: &ResolvedPaint,
    ) -> Result<(), RenderError> {
        let n = usize::from(count);
        let raster = self.transform * local;
        let [c0, c1, c2, c3, ..] = raster.as_coeffs();
        let det = c0.mul_add(c3, -(c1 * c2));
        if !det.is_finite() || det.abs() <= 1e-12 {
            return Ok(());
        }
        let mut dev = [Point::ZERO; 8];
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (dst, &src) in dev[..n].iter_mut().zip(&vertices[..n]) {
            let p = raster * src;
            if !p.x.is_finite() || !p.y.is_finite() {
                return Ok(());
            }
            *dst = p;
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let x0 = (min_x - 1.0).floor();
        let y0 = (min_y - 1.0).floor();
        let x1 = (max_x + 1.0).ceil();
        let y1 = (max_y + 1.0).ceil();
        if self.is_surface_pass()
            && Rect::new(x0, y0, x1, y1)
                .intersect(self.visible_rect())
                .is_zero_area()
        {
            return Ok(());
        }
        if det < 0.0 {
            if concave_notch {
                dev[..n - 1].reverse();
            } else {
                dev[..n].reverse();
            }
        }
        let convex_affine = if matches!(paint, ResolvedPaint::Solid(_)) {
            [0.0; 8]
        } else {
            affine(raster)
        };
        let mut inst = self.base(KIND_CONVEX, convex_affine, self.clip);
        inst.bounds = [f32_f64(x0), f32_f64(y0), f32_f64(x1), f32_f64(y1)];
        if self.clip.is_none() {
            self.command_bounds = inst.bounds;
        }
        pack_device_vertices(&mut inst, &dev[..n]);
        inst.uv[0] = f32::from(count);
        let paint_data = if let ResolvedPaint::Shader(shader) = paint {
            self.shader_paint(
                shader,
                super::prepared::vertices_bounds(&vertices[..n]),
                raster,
            )?
        } else {
            self.resolved_paint(paint)
        };
        self.apply_paint(&mut inst, &paint_data);
        if concave_notch {
            // A single-reflex polygon with reflex vertex `r = dev[n - 1]` is
            // star-shaped from `r`: fanning from `r` across `dev[0..n - 1]`
            // yields `n - 2` strictly disjoint positive-area convex triangles
            // partitioned along internal diagonals by `hard_cut_reject`, keeping
            // `convex_eval` free of any notch loop or extra register pressure.
            let r = dev[n - 1];
            let tris = n - 2;
            #[expect(
                clippy::float_cmp,
                reason = "exact unit-opacity test avoids libm fmaf on non-FMA targets"
            )]
            let opaque_solid =
                paint_data.kind == PAINT_SOLID && inst.color[3] * inst.params[1] == 1.0;
            for k in 0..tris {
                let tri = [r, dev[k], dev[k + 1]];
                let tx0 = (tri[0].x.min(tri[1].x).min(tri[2].x) - 1.0).floor();
                let ty0 = (tri[0].y.min(tri[1].y).min(tri[2].y) - 1.0).floor();
                let tx1 = (tri[0].x.max(tri[1].x).max(tri[2].x) + 1.0).ceil();
                let ty1 = (tri[0].y.max(tri[1].y).max(tri[2].y) + 1.0).ceil();
                let mut tri_inst = inst;
                tri_inst.bounds = [f32_f64(tx0), f32_f64(ty0), f32_f64(tx1), f32_f64(ty1)];
                pack_device_tri(&mut tri_inst, &tri);
                tri_inst.uv[0] = 3.0;
                let check_inset = opaque_solid && (tx1 - tx0) >= 4.0 && (ty1 - ty0) >= 4.0;
                let (inset_ok, outset_ok) = convex_hull_flags(&tri, check_inset);
                let mut hard_mask = 0_u16;
                if k > 0 {
                    hard_mask |= 1 << 0;
                }
                if k + 1 < tris {
                    hard_mask |= 1 << 2;
                }
                let flags: u16 =
                    u16::from(inset_ok) | (hard_mask << 1) | (u16::from(outset_ok) << 10);
                tri_inst.uv[1] = f32::from(flags);
                self.push_instance(&tri_inst);
            }
            return Ok(());
        }
        // Check whether the AA-inset polygon (`vs_opaque`) is non-empty and
        // preserves every edge orientation so `vs_opaque` can emit each vertex
        // in O(1) with zero loops or local arrays.
        #[expect(
            clippy::float_cmp,
            reason = "exact unit-opacity test avoids libm fmaf on non-FMA targets"
        )]
        let opaque_solid = paint_data.kind == PAINT_SOLID
            && inst.color[3] * inst.params[1] == 1.0
            && (max_x - min_x) >= 6.0
            && (max_y - min_y) >= 6.0;
        let (inset_ok, outset_ok) = convex_hull_flags(&dev[..n], opaque_solid);
        let flags: u16 = u16::from(inset_ok) | (u16::from(outset_ok) << 10);
        inst.uv[1] = f32::from(flags);
        self.push_instance(&inst);
        Ok(())
    }

    /// Single-pass direct streaming of a flat volatile solid-paint display list
    /// straight into `self.frame.instances`, bypassing `prepared::Op` and
    /// `Realization<Emission>` allocations and `glyph::run_bounds` pre-scans.
    #[expect(
        clippy::too_many_lines,
        clippy::float_cmp,
        reason = "flat leaf dispatcher mirroring prepared::Lowerer + Lowering::realize in one pass"
    )]
    fn stream_commands(
        &mut self,
        layer: LayerId,
        source: &cherenkov::DisplayList,
        storage: &mut EmissionStorage,
        glyphs: &GlyphContext<'_>,
        command_revision: u64,
    ) -> Result<super::present::ColorRange, RenderError> {
        if self.frame.compact_glyphs.is_active()
            && let Some(range) = self.try_stream_commands_compact(
                layer,
                source,
                glyphs,
                true,
                None,
                command_revision,
            )?
        {
            return Ok(range);
        }
        let commands = source.commands();
        let first_command = self.frame.commands.len();
        let first_instance = self.frame.instances.len();
        let saved_clip = if self.clip.is_some() && self.clip_covers_viewport() {
            self.clip.take()
        } else {
            None
        };
        self.set_image(None);
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if commands.len() >= 4096
            && self.clip.is_none()
            && self.mask_pending.is_none()
            && self.opens.is_empty()
            && storage.stream_polylines.is_empty()
            && let Some(range) = self.try_stream_commands_parallel(
                layer,
                commands,
                command_revision,
                saved_clip
                    .and_then(|clip| clip.mask)
                    .map(|_| glyphs.live_stamp),
            )
        {
            if saved_clip.is_some() {
                self.clip = saved_clip;
            }
            return Ok(range);
        }
        self.frame.instances.reserve_hint(commands.len());
        self.frame.commands.reserve(commands.len());
        let mut layer_range = super::present::ColorRange::Standard;
        let mut transform_stack = [Affine::IDENTITY; 8];
        let mut transform_depth = 0_usize;
        let mut st = self.stream_transform();
        let vis = self.is_surface_pass().then(|| self.visible_rect());
        let unclipped = self.clip.is_none();
        let is_src_over = self
            .frame
            .open
            .as_ref()
            .is_some_and(|o| o.pipeline == PipelineKind::SrcOver);
        for entry in &mut storage.stream_polylines {
            entry.used = false;
        }
        let mut glyph_cache = StreamGlyphCacheTable::new();
        let mut err = None;
        for (i, cmd) in commands.iter().enumerate() {
            match cmd {
                cherenkov::Command::BeginTransform { transform, .. } => {
                    transform_stack[transform_depth] = self.transform;
                    transform_depth += 1;
                    self.transform *= *transform;
                    st = self.stream_transform();
                    glyph_cache.clear();
                    continue;
                }
                cherenkov::Command::End => {
                    transform_depth -= 1;
                    self.transform = transform_stack[transform_depth];
                    st = self.stream_transform();
                    glyph_cache.clear();
                    continue;
                }
                _ => {}
            }
            self.command_bounds = super::damage::UNSET_BOUNDS;
            self.frame.instances.arm_command_first();
            let res: Result<(), RenderError> = match cmd {
                cherenkov::Command::Fill {
                    shape,
                    paint: cherenkov::Paint::Solid(color),
                } => {
                    let c = color.components;
                    let r = super::content_range::working(c, 1.0);
                    layer_range = layer_range.max(r);
                    if let Some(open) = &mut self.frame.open
                        && open.color_range != super::present::ColorRange::HighDynamicRange
                    {
                        open.color_range = open.color_range.max(r);
                    }
                    match shape {
                        ShapeData::Path { elements, rule } => {
                            if unclipped
                                && self.try_emit_streaming_convex_path(elements, c, &st, vis)
                            {
                                Ok(())
                            } else {
                                let resolved = ResolvedPaint::Solid(c);
                                if let Some((verts, count, concave_notch)) =
                                    super::prepared::extract_convex(elements)
                                {
                                    self.emit_convex_analytic(
                                        Affine::IDENTITY,
                                        &verts,
                                        count,
                                        concave_notch,
                                        &resolved,
                                    )
                                } else {
                                    let content = path::hash_elements(
                                        elements,
                                        match rule {
                                            FillRule::NonZero => 0,
                                            FillRule::EvenOdd => 1,
                                        },
                                    );
                                    self.path(
                                        content,
                                        *rule,
                                        (
                                            || BezPath::from_vec(elements.to_vec()),
                                            || {
                                                let slice: &[PathEl] = elements;
                                                kurbo::Shape::bounding_box(&slice)
                                            },
                                        ),
                                        &resolved,
                                        glyphs,
                                        &mut storage.geometry,
                                    )
                                    .map(|_| ())
                                }
                            }
                        }
                        ShapeData::Ellipse(ellipse) if unclipped && is_src_over => {
                            let (radii, rot) = ellipse.radii_and_rotation();
                            let (rad_x, rad_y) = (radii.x, radii.y);
                            if rad_x <= 0.0 || rad_y <= 0.0 {
                                Ok(())
                            } else if rot == 0.0 {
                                let center = ellipse.center();
                                let [t0, t1, t2, t3, t4, t5] = st.coeffs;
                                let (center_x, center_y) = if st.axis_aligned {
                                    (t0.mul_add(center.x, t4), t3.mul_add(center.y, t5))
                                } else {
                                    (
                                        t0.mul_add(center.x, t2.mul_add(center.y, t4)),
                                        t1.mul_add(center.x, t3.mul_add(center.y, t5)),
                                    )
                                };
                                let bx = rad_x + st.margin;
                                let by = rad_y + st.margin;
                                let (rx, ry) = if st.axis_aligned {
                                    (t0.abs() * bx, t3.abs() * by)
                                } else {
                                    (
                                        t0.abs().mul_add(bx, t2.abs() * by),
                                        t1.abs().mul_add(bx, t3.abs() * by),
                                    )
                                };
                                let dx0 = center_x - rx;
                                let dy0 = center_y - ry;
                                let dx1 = center_x + rx;
                                let dy1 = center_y + ry;
                                if vis.is_none_or(|v| {
                                    dx1 > v.x0 && dx0 < v.x1 && dy1 > v.y0 && dy0 < v.y1
                                }) {
                                    self.command_bounds =
                                        [f32_f64(dx0), f32_f64(dy0), f32_f64(dx1), f32_f64(dy1)];
                                    let mut inst = self.base(
                                        KIND_FILL,
                                        [
                                            f32_f64(t0),
                                            f32_f64(t1),
                                            f32_f64(t2),
                                            f32_f64(t3),
                                            f32_f64(center_x),
                                            f32_f64(center_y),
                                            0.0,
                                            0.0,
                                        ],
                                        None,
                                    );
                                    let bxf = f32_f64(bx);
                                    let byf = f32_f64(by);
                                    let af = f32_f64(rad_x);
                                    inst.bounds = [-bxf, -byf, bxf, byf];
                                    inst.shape = Shape {
                                        half: [af, f32_f64(rad_y)],
                                        aspect: f32_f64(rad_y / rad_x),
                                        exponent: 2.0,
                                        radii: [af; 4],
                                    };
                                    inst.color = c;
                                    inst.meta[1] = PAINT_SOLID;
                                    self.push_instance(&inst);
                                }
                                Ok(())
                            } else {
                                let paint_data = PaintData {
                                    kind: PAINT_SOLID,
                                    color: c,
                                    ..PaintData::default()
                                };
                                match box_shape(shape) {
                                    Ok(Some(boxed)) => self.shaped(
                                        &ShapedGeometry {
                                            kind: KIND_FILL,
                                            local: boxed.extra,
                                            ambient: Affine::IDENTITY,
                                            shape: boxed.shape,
                                            inner: None,
                                            bounds: boxed.bounds,
                                            extra_margin: 0.0,
                                            param_x: 0.0,
                                            flags: 0,
                                        },
                                        |_| Ok(paint_data),
                                    ),
                                    Ok(None) => Ok(()),
                                    Err(e) => Err(e),
                                }
                            }
                        }
                        _ => match box_shape(shape) {
                            Ok(Some(boxed)) => {
                                let paint_data = PaintData {
                                    kind: PAINT_SOLID,
                                    color: c,
                                    ..PaintData::default()
                                };
                                self.shaped(
                                    &ShapedGeometry {
                                        kind: KIND_FILL,
                                        local: boxed.extra,
                                        ambient: Affine::IDENTITY,
                                        shape: boxed.shape,
                                        inner: None,
                                        bounds: boxed.bounds,
                                        extra_margin: 0.0,
                                        param_x: 0.0,
                                        flags: 0,
                                    },
                                    |_| Ok(paint_data),
                                )
                            }
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        },
                    }
                }
                cherenkov::Command::Stroke {
                    shape,
                    stroke,
                    paint: cherenkov::Paint::Solid(color),
                } => {
                    let c = color.components;
                    let r = super::content_range::working(c, 1.0);
                    layer_range = layer_range.max(r);
                    if let Some(open) = &mut self.frame.open
                        && open.color_range != super::present::ColorRange::HighDynamicRange
                    {
                        open.color_range = open.color_range.max(r);
                    }
                    if let Err(e) = cherenkov::lowering::check_dashes(stroke) {
                        Err(e)
                    } else {
                        let hw = stroke.width * 0.5;
                        match shape {
                            ShapeData::Line(line)
                                if stroke.dash_pattern.is_empty()
                                    && stroke.start_cap == stroke.end_cap =>
                            {
                                let span = line.p1 - line.p0;
                                let len = span.hypot();
                                if len <= 0.0 || hw <= 0.0 {
                                    Ok(())
                                } else if unclipped && is_src_over {
                                    let mid_x = f64::midpoint(line.p0.x, line.p1.x);
                                    let mid_y = f64::midpoint(line.p0.y, line.p1.y);
                                    let inv = len.recip();
                                    let dx = span.x * inv;
                                    let dy = span.y * inv;
                                    let half_x = match stroke.start_cap {
                                        kurbo::Cap::Butt => len * 0.5,
                                        _ => len.mul_add(0.5, hw),
                                    };
                                    let [t0, t1, t2, t3, t4, t5] = st.coeffs;
                                    let (a0, a1, a2, a3, a4, a5) = if st.axis_aligned {
                                        (
                                            t0 * dx,
                                            t3 * dy,
                                            -(t0 * dy),
                                            t3 * dx,
                                            t0.mul_add(mid_x, t4),
                                            t3.mul_add(mid_y, t5),
                                        )
                                    } else {
                                        (
                                            t0.mul_add(dx, t2 * dy),
                                            t1.mul_add(dx, t3 * dy),
                                            t2.mul_add(dx, -(t0 * dy)),
                                            t3.mul_add(dx, -(t1 * dy)),
                                            t0.mul_add(mid_x, t2.mul_add(mid_y, t4)),
                                            t1.mul_add(mid_x, t3.mul_add(mid_y, t5)),
                                        )
                                    };
                                    let bx = half_x + st.margin;
                                    let by = hw + st.margin;
                                    let rx = a0.abs().mul_add(bx, a2.abs() * by);
                                    let ry = a1.abs().mul_add(bx, a3.abs() * by);
                                    let dx0 = a4 - rx;
                                    let dy0 = a5 - ry;
                                    let dx1 = a4 + rx;
                                    let dy1 = a5 + ry;
                                    if vis.is_none_or(|v| {
                                        dx1 > v.x0 && dx0 < v.x1 && dy1 > v.y0 && dy0 < v.y1
                                    }) {
                                        self.command_bounds = [
                                            f32_f64(dx0),
                                            f32_f64(dy0),
                                            f32_f64(dx1),
                                            f32_f64(dy1),
                                        ];
                                        let hwf = f32_f64(hw);
                                        let half = [f32_f64(half_x), hwf];
                                        let radii = if stroke.start_cap == kurbo::Cap::Round {
                                            [hwf; 4]
                                        } else {
                                            [0.0; 4]
                                        };
                                        let mut inst = self.base(
                                            KIND_FILL,
                                            [
                                                f32_f64(a0),
                                                f32_f64(a1),
                                                f32_f64(a2),
                                                f32_f64(a3),
                                                f32_f64(a4),
                                                f32_f64(a5),
                                                0.0,
                                                0.0,
                                            ],
                                            None,
                                        );
                                        let bxf = f32_f64(bx);
                                        let byf = f32_f64(by);
                                        inst.bounds = [-bxf, -byf, bxf, byf];
                                        inst.shape = Shape {
                                            half,
                                            aspect: 1.0,
                                            exponent: 2.0,
                                            radii,
                                        };
                                        inst.color = c;
                                        inst.meta[1] = PAINT_SOLID;
                                        if a1 == 0.0 && a2 == 0.0 && (rx * ry * 4.0) >= 4096.0 {
                                            self.push_shaped(
                                                inst,
                                                Affine::new([a0, a1, a2, a3, a4, a5]),
                                                super::prepared::rect_around_origin(half),
                                                st.margin,
                                            );
                                        } else {
                                            self.push_instance(&inst);
                                        }
                                    }
                                    Ok(())
                                } else {
                                    let mid = line.p0 + span * 0.5;
                                    let inv = len.recip();
                                    let dx = span.x * inv;
                                    let dy = span.y * inv;
                                    let extra = Affine::new([dx, dy, -dy, dx, mid.x, mid.y]);
                                    let half = match stroke.start_cap {
                                        kurbo::Cap::Butt => [f32_f64(len * 0.5), f32_f64(hw)],
                                        _ => [f32_f64(len.mul_add(0.5, hw)), f32_f64(hw)],
                                    };
                                    let radii = if stroke.start_cap == kurbo::Cap::Round {
                                        [f32_f64(hw); 4]
                                    } else {
                                        [0.0; 4]
                                    };
                                    let paint_data = PaintData {
                                        kind: PAINT_SOLID,
                                        color: c,
                                        ..PaintData::default()
                                    };
                                    self.shaped(
                                        &ShapedGeometry {
                                            kind: KIND_FILL,
                                            local: extra,
                                            ambient: Affine::IDENTITY,
                                            shape: Shape {
                                                half,
                                                aspect: 1.0,
                                                exponent: 2.0,
                                                radii,
                                            },
                                            inner: None,
                                            bounds: super::prepared::rect_around_origin(half),
                                            extra_margin: 0.0,
                                            param_x: 0.0,
                                            flags: 0,
                                        },
                                        |_| Ok(paint_data),
                                    )
                                }
                            }
                            ShapeData::Path { elements, .. } => {
                                if is_src_over
                                    && self.try_emit_streaming_opaque_polyline(
                                        elements,
                                        stroke,
                                        c,
                                        &st,
                                        vis,
                                        &mut storage.stream_polylines,
                                    )
                                {
                                    Ok(())
                                } else if stroke.dash_pattern.is_empty()
                                    && hw > 0.0
                                    && hw.is_finite()
                                    && stroke.miter_limit.is_finite()
                                    && stroke.miter_limit >= 0.0
                                    && let Some((verts, count, closed)) =
                                        super::prepared::extract_polyline(elements)
                                {
                                    let resolved = ResolvedPaint::Solid(c);
                                    self.emit_polyline(
                                        Affine::IDENTITY,
                                        &verts,
                                        count,
                                        closed,
                                        hw,
                                        stroke.miter_limit,
                                        stroke.start_cap,
                                        stroke.end_cap,
                                        stroke.join,
                                        &resolved,
                                        glyphs,
                                        &mut storage.geometry,
                                    )
                                    .map(|_| ())
                                } else {
                                    let resolved = ResolvedPaint::Solid(c);
                                    let tolerance =
                                        path::FLATTEN / self.transform.spectral_norm().max(1e-12);
                                    let outline = OutlineRef::Stroke { shape, stroke };
                                    self.path(
                                        outline.content(tolerance),
                                        FillRule::NonZero,
                                        (|| outline.build(tolerance), || outline.bounds()),
                                        &resolved,
                                        glyphs,
                                        &mut storage.geometry,
                                    )
                                    .map(|_| ())
                                }
                            }
                            _ => {
                                let boxed_res = if stroke.dash_pattern.is_empty() {
                                    box_shape(shape)
                                } else {
                                    Ok(None)
                                };
                                match boxed_res {
                                    Err(e) => Err(e),
                                    Ok(Some(boxed))
                                        if super::prepared::analytic_join(boxed.shape, stroke) =>
                                    {
                                        let paint_data = PaintData {
                                            kind: PAINT_SOLID,
                                            color: c,
                                            ..PaintData::default()
                                        };
                                        if super::prepared::shape_is_offsettable(boxed.shape) {
                                            let mut outer = boxed.shape;
                                            let hwf = f32_f64(hw);
                                            outer.half[0] += hwf;
                                            outer.half[1] += hwf;
                                            for r in &mut outer.radii {
                                                if *r > 0.0 {
                                                    *r += hwf;
                                                } else if stroke.join == kurbo::Join::Round {
                                                    *r = hwf;
                                                }
                                            }
                                            let mut inner = boxed.shape;
                                            let has_inner =
                                                inner.half[0] > hwf && inner.half[1] > hwf;
                                            let inner_opt = if has_inner {
                                                inner.half[0] -= hwf;
                                                inner.half[1] -= hwf;
                                                for r in &mut inner.radii {
                                                    *r = (*r - hwf).max(0.0);
                                                }
                                                Some(inner)
                                            } else {
                                                None
                                            };
                                            let flags = if has_inner { FLAG_HAS_INNER } else { 0 };
                                            self.shaped(
                                                &ShapedGeometry {
                                                    kind: KIND_STROKE_OFFSET,
                                                    local: boxed.extra,
                                                    ambient: Affine::IDENTITY,
                                                    shape: outer,
                                                    inner: inner_opt,
                                                    bounds: boxed.bounds,
                                                    extra_margin: hw,
                                                    param_x: hwf,
                                                    flags,
                                                },
                                                |_| Ok(paint_data),
                                            )
                                        } else {
                                            self.shaped(
                                                &ShapedGeometry {
                                                    kind: KIND_STROKE_DIST,
                                                    local: boxed.extra,
                                                    ambient: Affine::IDENTITY,
                                                    shape: boxed.shape,
                                                    inner: None,
                                                    bounds: boxed.bounds,
                                                    extra_margin: hw,
                                                    param_x: f32_f64(hw),
                                                    flags: 0,
                                                },
                                                |_| Ok(paint_data),
                                            )
                                        }
                                    }
                                    Ok(None) if stroke.dash_pattern.is_empty() => Ok(()),
                                    Ok(_) => {
                                        let resolved = ResolvedPaint::Solid(c);
                                        let tolerance = path::FLATTEN
                                            / self.transform.spectral_norm().max(1e-12);
                                        let outline = OutlineRef::Stroke { shape, stroke };
                                        self.path(
                                            outline.content(tolerance),
                                            FillRule::NonZero,
                                            (|| outline.build(tolerance), || outline.bounds()),
                                            &resolved,
                                            glyphs,
                                            &mut storage.geometry,
                                        )
                                        .map(|_| ())
                                    }
                                }
                            }
                        }
                    }
                }
                cherenkov::Command::Shadow { shape, shadow } => {
                    let color_rgba = shadow.color.components;
                    let color_range = super::content_range::working(color_rgba, 1.0);
                    layer_range = layer_range.max(color_range);
                    if let Some(open) = &mut self.frame.open
                        && open.color_range != super::present::ColorRange::HighDynamicRange
                    {
                        open.color_range = open.color_range.max(color_range);
                    }
                    match box_shape(shape) {
                        Err(e) => Err(e),
                        Ok(None) => Ok(()),
                        Ok(Some(boxed)) => {
                            let mut shadow_shape = boxed.shape;
                            let spread = f32_f64(shadow.spread);
                            shadow_shape.half[0] += spread;
                            shadow_shape.half[1] += spread;
                            if shadow_shape.half[0] > 0.0 && shadow_shape.half[1] > 0.0 {
                                for rad in &mut shadow_shape.radii {
                                    if *rad > 0.0 {
                                        *rad = (*rad + spread).max(0.0);
                                    }
                                }
                                let bounds = super::prepared::rect_around_origin(shadow_shape.half);
                                let sigma_eff = super::prepared::shadow_sigma(shadow.sigma);
                                let margin = shadow_margin(sigma_eff, color_rgba, st.margin);
                                let inflated = bounds.inflate(margin, margin);
                                let local = Affine::translate(shadow.offset) * boxed.extra;
                                let to_device = self.transform * local;
                                let device_b = Self::device_bbox_fast(to_device, inflated);
                                if vis.is_none_or(|v| !device_b.intersect(v).is_zero_area()) {
                                    if self.clip.is_none() {
                                        self.command_bounds = [
                                            f32_f64(device_b.x0),
                                            f32_f64(device_b.y0),
                                            f32_f64(device_b.x1),
                                            f32_f64(device_b.y1),
                                        ];
                                    }
                                    let cover = match commands.get(i + 1) {
                                        Some(cherenkov::Command::Fill {
                                            shape: next_shape,
                                            paint: cherenkov::Paint::Solid(next_c),
                                        }) if next_c.components[3] == 1.0 => {
                                            match box_shape(next_shape).ok().flatten() {
                                                Some(next_boxed) => {
                                                    let relative =
                                                        local.inverse() * next_boxed.extra;
                                                    let [sx, ky, kx, sy, ox, oy] =
                                                        relative.as_coeffs();
                                                    if [sx, ky, kx, sy] == [1.0, 0.0, 0.0, 1.0] {
                                                        let max_r = f64::from(
                                                            next_boxed
                                                                .shape
                                                                .radii
                                                                .iter()
                                                                .copied()
                                                                .fold(0.0, f32::max),
                                                        );
                                                        let cover_margin =
                                                            self.margin(self.transform) + 1.0;
                                                        Some(Cover {
                                                            wide: next_boxed.bounds.inset((
                                                                -cover_margin,
                                                                -(max_r + cover_margin),
                                                            )) + Vec2::new(ox, oy),
                                                            tall: next_boxed.bounds.inset((
                                                                -(max_r + cover_margin),
                                                                -cover_margin,
                                                            )) + Vec2::new(ox, oy),
                                                        })
                                                    } else {
                                                        None
                                                    }
                                                }
                                                None => None,
                                            }
                                        }
                                        _ => None,
                                    };
                                    self.emit_shadow(
                                        to_device,
                                        shadow_shape,
                                        inflated,
                                        sigma_eff,
                                        color_rgba,
                                        cover,
                                        glyphs,
                                        true,
                                    );
                                }
                            }
                            Ok(())
                        }
                    }
                }
                cherenkov::Command::Glyphs {
                    run,
                    paint: cherenkov::Paint::Solid(color),
                } => {
                    let c = color.components;
                    let r = super::content_range::working(c, 1.0);
                    layer_range = layer_range.max(r);
                    if let Some(open) = &mut self.frame.open
                        && open.color_range != super::present::ColorRange::HighDynamicRange
                    {
                        open.color_range = open.color_range.max(r);
                    }
                    if run.glyphs.is_empty() {
                        Ok(())
                    } else {
                        let before = self.frame.instances.len();
                        let resolved = ResolvedPaint::Solid(c);
                        let res = self.glyph_run_inner(
                            run,
                            &resolved,
                            glyphs,
                            Some((&commands[i..], &transform_stack[..transform_depth])),
                            Some(&mut glyph_cache),
                        );
                        if self.stream_needs_retained {
                            if let Err(e) = res {
                                err = Some(e);
                            }
                            break;
                        }
                        if self.frame.instances.len() > before {
                            self.has_volatile_glyphs = true;
                        }
                        res
                    }
                }
                _ => unreachable!("can_stream_directly filters every command"),
            };
            if let Err(e) = res {
                err = Some(e);
                break;
            }
            let first_sig = self
                .frame
                .instances
                .take_captured_first_sig(&self.frame.stops);
            self.frame.commands.push(super::damage::Command {
                instances_end: self.frame.instances.len(),
                revision: command_revision,
                bounds: self.command_bounds,
                first_sig,
            });
        }
        if saved_clip.is_some() {
            self.clip = saved_clip;
        }
        if transform_depth > 0 {
            self.transform = transform_stack[0];
        }
        if let Some(e) = err {
            return Err(e);
        }
        storage.stream_polylines.retain(|e| e.used);
        self.frame
            .command_sources
            .push(super::damage::CommandSource {
                commands: first_command..self.frame.commands.len(),
                instances: first_instance..self.frame.instances.len(),
                first_op: 0,
                root: self.root_target,
                layer,
                mask_epoch: self
                    .clip
                    .and_then(|clip| clip.mask)
                    .map(|_| glyphs.live_stamp),
            });
        Ok(layer_range)
    }

    /// Dedicated compact 32-byte solid-glyph streaming loop for single-pass
    /// pure-glyph frames. Materializes and delegates to [`Self::stream_commands`]
    /// if any command requires full 176-byte `Instance` records.
    #[inline(never)]
    fn try_lower_retained_compact(
        &mut self,
        id: LayerId,
        content: &mut ContentData,
        glyphs: &GlyphContext<'_>,
    ) -> Result<bool, RenderError> {
        let fallback_rev = match content.stream_revision {
            Some((rev, tf)) if !content.replaced_this_frame && tf == self.transform => rev,
            _ => self.frame.revision,
        };
        let (ops_len, range) = {
            let (ops, emissions, source) = content.retained.prepared_source();
            (
                ops.len(),
                self.try_stream_commands_compact(
                    id,
                    source,
                    glyphs,
                    false,
                    Some(emissions),
                    fallback_rev,
                )?,
            )
        };
        let Some(range) = range else {
            return Ok(false);
        };
        let replaced = std::mem::take(&mut content.replaced_this_frame);
        if ops_len > 1 {
            if replaced {
                content.replace_streak = content.replace_streak.saturating_add(1);
            } else {
                content.replace_streak = 0;
            }
            if content.last_transform == Some(self.transform) {
                content.transform_streak = 0;
            } else {
                if content.last_transform.is_some() {
                    content.transform_streak = content.transform_streak.saturating_add(1);
                }
                content.last_transform = Some(self.transform);
            }
        }
        content.stream_revision = Some((fallback_rev, self.transform));
        content.range = Some(range);
        self.layers_composed += 1;
        Ok(true)
    }

    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        reason = "compact solid-glyph streaming loop with exact rollback to standard streaming"
    )]
    fn try_stream_commands_compact(
        &mut self,
        layer: LayerId,
        source: &cherenkov::DisplayList,
        glyphs: &GlyphContext<'_>,
        allow_stream_needs_retained: bool,
        revisions: Option<&[Realization<Emission>]>,
        fallback_revision: u64,
    ) -> Result<Option<super::present::ColorRange>, RenderError> {
        let commands = source.commands();
        let saved_clip = if self.clip.is_some() && self.clip_covers_viewport() {
            self.clip.take()
        } else {
            None
        };
        let is_src_over = self
            .frame
            .open
            .as_ref()
            .is_some_and(|o| o.pipeline == PipelineKind::SrcOver);
        if self.clip.is_some() || self.mask_pending.is_some() || !is_src_over {
            if saved_clip.is_some() {
                self.clip = saved_clip;
            }
            self.frame.materialize_compact_glyphs();
            return Ok(None);
        }
        self.set_image(None);
        let first_command = self.frame.commands.len();
        let first_instance = self.frame.compact_glyphs.len();
        let prev_pending = self.pending.len();
        let prev_cell_patches = self.cell_patches.len();
        let prev_mask_patches = self.mask_patches.len();
        let prev_epatch = self.emission_patches.len();
        let prev_glyphs = self.glyphs;
        let prev_has_volatile = self.has_volatile_glyphs;
        let prev_open = self.frame.open.as_ref().map(OpenPass::checkpoint);
        let saved_transform = self.transform;
        let size_bits = [self.width, self.height].map(f32::to_bits);
        self.frame.commands.reserve(commands.len());
        let mut layer_range = super::present::ColorRange::Standard;
        let mut transform_stack = [Affine::IDENTITY; 8];
        let mut transform_depth = 0_usize;
        let mut glyph_cache = StreamGlyphCacheTable::new();
        let mut glyph_cmd_idx = 0_usize;
        let mut err = None;
        let mut fallback = false;
        for (i, cmd) in commands.iter().enumerate() {
            match cmd {
                cherenkov::Command::BeginTransform { transform, .. } => {
                    if transform_depth >= transform_stack.len() {
                        fallback = true;
                        break;
                    }
                    transform_stack[transform_depth] = self.transform;
                    transform_depth += 1;
                    self.transform *= *transform;
                    glyph_cache.clear();
                }
                cherenkov::Command::End => {
                    if transform_depth == 0 {
                        fallback = true;
                        break;
                    }
                    transform_depth -= 1;
                    self.transform = transform_stack[transform_depth];
                    glyph_cache.clear();
                }
                cherenkov::Command::Glyphs {
                    run,
                    paint: cherenkov::Paint::Solid(color),
                } => {
                    if !matches!(run.style, cherenkov::GlyphStyle::Fill) {
                        fallback = true;
                        break;
                    }
                    if run.glyphs.is_empty() {
                        continue;
                    }
                    let c = color.components;
                    let r = super::content_range::working(c, 1.0);
                    layer_range = layer_range.max(r);
                    if let Some(open) = &mut self.frame.open
                        && open.color_range != super::present::ColorRange::HighDynamicRange
                    {
                        open.color_range = open.color_range.max(r);
                    }
                    self.command_bounds = super::damage::UNSET_BOUNDS;
                    self.frame.compact_glyphs.arm_command_first();
                    let before = self.frame.compact_glyphs.len();
                    let resolved = ResolvedPaint::Solid(c);
                    let res = self.glyph_run_inner(
                        run,
                        &resolved,
                        glyphs,
                        Some((&commands[i..], &transform_stack[..transform_depth])),
                        Some(&mut glyph_cache),
                    );
                    if let Err(e) = res {
                        err = Some(e);
                        break;
                    }
                    if self.stream_needs_retained {
                        if allow_stream_needs_retained {
                            break;
                        }
                        self.stream_needs_retained = false;
                        fallback = true;
                        break;
                    }
                    if !self.frame.compact_glyphs.is_active() {
                        fallback = true;
                        break;
                    }
                    if self.frame.compact_glyphs.len() > before {
                        self.has_volatile_glyphs = true;
                    }
                    let first_sig = self.frame.compact_glyphs.take_captured_first_sig();
                    let revision = revisions
                        .and_then(|ems| ems.get(glyph_cmd_idx))
                        .filter(|r| r.valid)
                        .and_then(|r| r.data.as_ref())
                        .filter(|e| {
                            e.transform == saved_transform && e.size.map(f32::to_bits) == size_bits
                        })
                        .map_or(fallback_revision, |e| e.revision);
                    glyph_cmd_idx += 1;
                    self.frame.commands.push(super::damage::Command {
                        instances_end: self.frame.compact_glyphs.len(),
                        revision,
                        bounds: self.command_bounds,
                        first_sig,
                    });
                }
                _ => {
                    fallback = true;
                    break;
                }
            }
        }
        if saved_clip.is_some() {
            self.clip = saved_clip;
        }
        if transform_depth > 0 {
            self.transform = saved_transform;
        }
        if let Some(e) = err {
            return Err(e);
        }
        if fallback {
            self.frame.commands.truncate(first_command);
            if self.frame.compact_glyphs.is_active() {
                self.frame.compact_glyphs.truncate(first_instance);
                self.frame.materialize_compact_glyphs();
            } else {
                self.frame.instances.truncate(first_instance);
            }
            for raster in &self.pending[prev_pending..] {
                match raster {
                    glyph::PendingRaster::Glyph { key, .. } => {
                        self.anchor_scratch.pending_glyphs.remove(key);
                    }
                    glyph::PendingRaster::ShadowMask { key, .. } => {
                        self.anchor_scratch.pending_shadow_masks.remove(key);
                        self.anchor_scratch.last_shadow_mask = None;
                    }
                    _ => {}
                }
            }
            self.pending.truncate(prev_pending);
            self.cell_patches.truncate(prev_cell_patches);
            self.mask_patches.truncate(prev_mask_patches);
            self.emission_patches.truncate(prev_epatch);
            self.glyphs = prev_glyphs;
            self.has_volatile_glyphs = prev_has_volatile;
            if let (Some(open), Some(checkpoint)) = (&mut self.frame.open, prev_open) {
                open.rewind(&checkpoint);
            }
            return Ok(None);
        }
        if !self.stream_needs_retained {
            self.frame
                .command_sources
                .push(super::damage::CommandSource {
                    commands: first_command..self.frame.commands.len(),
                    instances: first_instance..self.frame.compact_glyphs.len(),
                    first_op: 0,
                    root: self.root_target,
                    layer,
                    mask_epoch: None,
                });
        }
        Ok(Some(layer_range))
    }

    /// Captures transform-derived constants once per `stream_commands` scope
    /// (and on `BeginTransform`/`End`) so per-command fast paths avoid
    /// repeating `margin`, `isotropic_scale`, and determinant checks.
    #[inline]
    fn stream_transform(&mut self) -> StreamTransform {
        let coeffs = self.transform.as_coeffs();
        let [t0, t1, t2, t3, _, _] = coeffs;
        StreamTransform {
            coeffs,
            axis_aligned: t1 == 0.0 && t2 == 0.0,
            det: t0.mul_add(t3, -(t1 * t2)),
            iso_scale: isotropic_scale(self.transform),
            margin: self.margin(self.transform),
        }
    }

    /// Single-pass `f32` streaming fast path for unclipped strictly convex
    /// solid-paint `3..=8`-vertex polygons: transforms into device space,
    /// culls offscreen polygons immediately, validates strict convexity, and
    /// computes hull flags without running `extract_convex` + `emit_convex_analytic`.
    #[inline]
    #[expect(
        clippy::too_many_lines,
        clippy::float_cmp,
        reason = "single-pass f32 convex polygon streaming fast path with exact unit-opacity check"
    )]
    fn try_emit_streaming_convex_path(
        &mut self,
        elements: &[PathEl],
        color: [f32; 4],
        st: &StreamTransform,
        vis: Option<Rect>,
    ) -> bool {
        if !st.det.is_finite() || st.det.abs() <= 1e-12 || elements.len() < 3 || elements.len() > 11
        {
            return false;
        }
        let mut iter = elements.iter();
        let Some(&PathEl::MoveTo(first)) = iter.next() else {
            return false;
        };
        let [t0, t1, t2, t3, t4, t5] = st.coeffs;
        let map_pt = |p: Point| -> [f32; 2] {
            if st.axis_aligned {
                [f32_f64(t0.mul_add(p.x, t4)), f32_f64(t3.mul_add(p.y, t5))]
            } else {
                [
                    f32_f64(t0.mul_add(p.x, t2.mul_add(p.y, t4))),
                    f32_f64(t1.mul_add(p.x, t3.mul_add(p.y, t5))),
                ]
            }
        };
        let p0 = map_pt(first);
        if !p0[0].is_finite() || !p0[1].is_finite() {
            return false;
        }
        let mut dev = [[0.0_f32; 2]; 8];
        dev[0] = p0;
        let mut n = 1_usize;
        let mut closed = false;
        let mut min_x = p0[0];
        let mut min_y = p0[1];
        let mut max_x = p0[0];
        let mut max_y = p0[1];
        for &el in iter {
            if closed {
                return false;
            }
            match el {
                PathEl::LineTo(p) => {
                    let dp = map_pt(p);
                    if !dp[0].is_finite() || !dp[1].is_finite() {
                        return false;
                    }
                    let prev = dev[n - 1];
                    let dx = dp[0] - prev[0];
                    let dy = dp[1] - prev[1];
                    if dx.mul_add(dx, dy * dy) <= 1e-10 {
                        continue;
                    }
                    if n >= 2 {
                        let fx = dp[0] - dev[0][0];
                        let fy = dp[1] - dev[0][1];
                        if fx.mul_add(fx, fy * fy) <= 1e-10 {
                            continue;
                        }
                    }
                    if n == 8 {
                        return false;
                    }
                    dev[n] = dp;
                    n += 1;
                    min_x = min_x.min(dp[0]);
                    min_y = min_y.min(dp[1]);
                    max_x = max_x.max(dp[0]);
                    max_y = max_y.max(dp[1]);
                }
                PathEl::ClosePath => closed = true,
                PathEl::MoveTo(_) | PathEl::QuadTo(..) | PathEl::CurveTo(..) => return false,
            }
        }
        if n >= 2 {
            let fx = dev[n - 1][0] - dev[0][0];
            let fy = dev[n - 1][1] - dev[0][1];
            if fx.mul_add(fx, fy * fy) <= 1e-10 {
                n -= 1;
            }
        }
        if !(3..=8).contains(&n) {
            return false;
        }
        let x0 = (min_x - 1.0).floor();
        let y0 = (min_y - 1.0).floor();
        let x1 = (max_x + 1.0).ceil();
        let y1 = (max_y + 1.0).ceil();
        if let Some(v) = vis
            && (f64::from(x1) <= v.x0
                || f64::from(x0) >= v.x1
                || f64::from(y1) <= v.y0
                || f64::from(y0) >= v.y1)
        {
            return true;
        }
        let mut area2 = 0.0_f32;
        let mut pos_count = 0_usize;
        let mut neg_count = 0_usize;
        let mut wraps = 0_u32;
        let mut e1x = dev[1][0] - dev[0][0];
        let mut e1y = dev[1][1] - dev[0][1];
        let mut e1_len2 = e1x.mul_add(e1x, e1y * e1y);
        let mut prev_upper = e1y > 0.0 || (e1y == 0.0 && e1x > 0.0);
        for k in 0..n {
            let a = dev[k];
            let b_idx = if k + 1 == n { 0 } else { k + 1 };
            let b = dev[b_idx];
            let c_idx = if b_idx + 1 == n { 0 } else { b_idx + 1 };
            let c = dev[c_idx];
            area2 += a[0].mul_add(b[1], -(b[0] * a[1]));
            let e2x = c[0] - b[0];
            let e2y = c[1] - b[1];
            let e2_len2 = e2x.mul_add(e2x, e2y * e2y);
            let cross = e1x.mul_add(e2y, -(e1y * e2x));
            let scale = e1_len2 * e2_len2;
            if scale <= 1e-12 || cross * cross <= 1e-10 * scale {
                return false;
            }
            if cross > 0.0 {
                pos_count += 1;
            } else {
                neg_count += 1;
            }
            let next_upper = e2y > 0.0 || (e2y == 0.0 && e2x > 0.0);
            if next_upper != prev_upper {
                wraps += 1;
                prev_upper = next_upper;
            }
            e1x = e2x;
            e1y = e2y;
            e1_len2 = e2_len2;
        }
        if area2.abs() <= 1e-4 || wraps != 2 || (pos_count != n && neg_count != n) {
            return false;
        }
        if neg_count == n {
            dev[..n].reverse();
        }
        let mut inst = self.base(KIND_CONVEX, [0.0; 8], None);
        inst.bounds = [x0, y0, x1, y1];
        self.command_bounds = inst.bounds;
        pack_device_vertices32(&mut inst, &dev[..n]);
        inst.color = color;
        inst.meta[1] = PAINT_SOLID;
        #[expect(clippy::cast_precision_loss, reason = "n is in 3..=8")]
        {
            inst.uv[0] = n as f32;
        }
        let opaque_solid =
            color[3] * inst.params[1] == 1.0 && (max_x - min_x) >= 6.0 && (max_y - min_y) >= 6.0;
        let (inset_ok, outset_ok) = convex_hull_flags32(&dev[..n], opaque_solid);
        let flags: u16 = u16::from(inset_ok) | (u16::from(outset_ok) << 10);
        inst.uv[1] = f32::from(flags);
        self.push_instance(&inst);
        true
    }

    /// Lowers large runs of simple flat streaming leaf children in parallel on
    /// `PreparationPool`, merging results back in exact paint order.
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        reason = "parallel single-layer streaming coordinates chunking, rayon fan-out, and parallel merge"
    )]
    fn try_stream_commands_parallel(
        &mut self,
        layer: LayerId,
        commands: &[cherenkov::Command],
        command_revision: u64,
        mask_epoch: Option<u64>,
    ) -> Option<super::present::ColorRange> {
        use rayon::prelude::*;

        const MIN_COMMANDS: usize = 4096;
        const MIN_CHUNK_COMMANDS: usize = 512;

        if commands.len() < MIN_COMMANDS {
            return None;
        }
        let mut initial_transform = self.transform;
        let mut slice_cmds = commands;
        while let Some(cherenkov::Command::BeginTransform { transform, end }) = slice_cmds.first()
            && (*end as usize) + 1 == slice_cmds.len()
            && matches!(slice_cmds.last(), Some(cherenkov::Command::End))
        {
            initial_transform *= *transform;
            slice_cmds = &slice_cmds[1..slice_cmds.len() - 1];
        }
        if slice_cmds.len() < MIN_COMMANDS {
            return None;
        }
        // Quick spot-check so unsupported command streams (e.g. text/rect/clip)
        // bail in O(1) without dispatching worker tasks.
        let is_fast_cmd = |cmd: &cherenkov::Command| {
            matches!(
                cmd,
                cherenkov::Command::Fill {
                    shape: ShapeData::Path { .. } | ShapeData::Ellipse(_),
                    paint: cherenkov::Paint::Solid(_),
                } | cherenkov::Command::Stroke {
                    shape: ShapeData::Line(_) | ShapeData::Path { .. },
                    paint: cherenkov::Paint::Solid(_),
                    ..
                }
            )
        };
        if !is_fast_cmd(&slice_cmds[0]) || !is_fast_cmd(&slice_cmds[slice_cmds.len() >> 1]) {
            return None;
        }
        let pool = self.preparation.and_then(super::PreparationPool::get)?;
        let open = self.frame.open.as_ref()?;
        if open.pipeline != PipelineKind::SrcOver
            || open.image.is_some()
            || open.mask.is_some()
            || open.source.is_some()
        {
            return None;
        }
        let maybe_coverage = open.maybe_coverage;
        let need_area = (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) == 0;
        if self.frame.compact_glyphs.is_active() {
            self.frame.materialize_compact_glyphs();
        }
        let vis = self.is_surface_pass().then(|| self.visible_rect());
        let compute_first_sig = self.frame.instances.is_direct();

        // Oversubscribe 4x relative to hardware threads so Rayon work-stealing
        // balances heterogeneous P+E cores (e.g. Apple M4 4P+6E).
        let target_chunks = (pool.current_num_threads() * 4)
            .min(slice_cmds.len() / MIN_CHUNK_COMMANDS)
            .max(1);
        let chunk_size = slice_cmds.len().div_ceil(target_chunks);
        let active_chunks = slice_cmds.len().div_ceil(chunk_size);
        let mut chunks = std::mem::take(&mut self.anchor_scratch.stream_chunks);
        if chunks.len() < active_chunks {
            chunks.resize_with(active_chunks, StreamWorkerChunk::default);
        }
        pool.install(|| {
            chunks[..active_chunks]
                .par_iter_mut()
                .zip(slice_cmds.par_chunks(chunk_size))
                .for_each(|(chunk, slice)| {
                    chunk.clear();
                    chunk.instances.reserve(slice.len());
                    chunk.commands.reserve(slice.len());
                    chunk.acc = stream_layer_parallel_into(
                        slice,
                        initial_transform,
                        command_revision,
                        vis,
                        maybe_coverage,
                        need_area,
                        compute_first_sig,
                        &mut chunk.instances,
                        &mut chunk.commands,
                        &mut chunk.tier_scratch,
                    );
                });
        });

        if chunks[..active_chunks].iter().any(|c| c.acc.is_none()) {
            self.anchor_scratch.stream_chunks = chunks;
            return None;
        }

        let active = &chunks[..active_chunks];
        let total_insts: usize = active.iter().map(|c| c.instances.len()).sum();
        let total_cmds: usize = active.iter().map(|c| c.commands.len()).sum();
        check_instance_bound(self.frame.instances.len() + total_insts);
        if total_insts > 0 {
            if let Some(open) = self.frame.open.as_ref()
                && open.variant != ShaderVariant::Simple
            {
                self.end_segment();
                if let Some(open) = &mut self.frame.open {
                    open.variant = ShaderVariant::Simple;
                }
            }
            if let Some(first) = active.iter().find_map(|chunk| chunk.instances.first()) {
                self.frame.instances.capture_first_from(first);
            }
        }
        let base_inst = self.frame.instances.len();
        let base_cmd = self.frame.commands.len();
        self.frame.instances.reserve(total_insts);
        self.frame.commands.reserve(total_cmds);
        let mut inst_spare = &mut self.frame.instances.spare_capacity_mut()[..total_insts];
        let mut cmd_spare = &mut self.frame.commands.spare_capacity_mut()[..total_cmds];
        let mut merge_jobs = Vec::with_capacity(active_chunks);
        let mut inst_cursor = base_inst;
        for chunk in active {
            let (dst_inst, rest_inst) = inst_spare.split_at_mut(chunk.instances.len());
            inst_spare = rest_inst;
            let (dst_cmd, rest_cmd) = cmd_spare.split_at_mut(chunk.commands.len());
            cmd_spare = rest_cmd;
            merge_jobs.push((dst_inst, dst_cmd, inst_cursor));
            inst_cursor += chunk.instances.len();
        }
        pool.install(|| {
            merge_jobs
                .into_par_iter()
                .zip(chunks[..active_chunks].par_iter_mut())
                .for_each(|((dst_inst, dst_cmd, inst_shift), chunk)| {
                    let src_inst: &[Instance] = &chunk.instances;
                    if !src_inst.is_empty() {
                        // SAFETY: `dst_inst.len() == src_inst.len()` and chunks own disjoint slices.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src_inst.as_ptr(),
                                dst_inst.as_mut_ptr().cast::<Instance>(),
                                src_inst.len(),
                            );
                        }
                    }
                    for (dst, cmd) in dst_cmd.iter_mut().zip(&chunk.commands) {
                        dst.write(super::damage::Command {
                            instances_end: cmd.instances_end + inst_shift,
                            revision: cmd.revision,
                            bounds: cmd.bounds,
                            first_sig: cmd.first_sig,
                        });
                    }
                });
        });
        // SAFETY: every slot in the reserved tail was initialized above.
        unsafe {
            self.frame.instances.set_len(base_inst + total_insts);
            self.frame.commands.set_len(base_cmd + total_cmds);
        }

        let mut layer_range = super::present::ColorRange::Standard;
        let mut run_flags = 0_u8;
        let mut run_analytic = false;
        let mut run_opaque = false;
        let mut run_area = 0.0_f32;
        let mut chunk_inst_base = base_inst;
        for chunk in &chunks[..active_chunks] {
            let acc = chunk
                .acc
                .as_ref()
                .expect("checked every chunk succeeded above");
            layer_range = layer_range.max(acc.color_range);
            run_flags |= acc.vertex_flags;
            run_analytic |= acc.has_analytic_path;
            run_opaque |= acc.has_opaque_interior;
            run_area += acc.opaque_area;
            if maybe_coverage {
                for promo in &chunk.tier_scratch {
                    self.frame.tier_scratch.push(TierPromotion {
                        src_index: instance_index(promo.src_index as usize + chunk_inst_base),
                        ..*promo
                    });
                }
            }
            chunk_inst_base += chunk.instances.len();
        }
        if let Some(open) = &mut self.frame.open {
            if open.color_range != super::present::ColorRange::HighDynamicRange {
                open.color_range = open.color_range.max(layer_range);
            }
            open.vertex_flags |= run_flags;
            open.has_analytic_path |= run_analytic;
            open.has_opaque_interior |= run_opaque;
            if (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) == 0 {
                open.opaque_area += run_area;
            }
        }
        self.frame
            .command_sources
            .push(super::damage::CommandSource {
                commands: base_cmd..(base_cmd + total_cmds),
                instances: base_inst..(base_inst + total_insts),
                first_op: 0,
                root: self.root_target,
                layer,
                mask_epoch,
            });
        self.anchor_scratch.stream_chunks = chunks;
        Some(layer_range)
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        clippy::float_cmp,
        reason = "parallel sibling streaming coordinates eligibility, rayon fan-out, and ordered merge"
    )]
    fn try_stream_children_parallel(
        &mut self,
        children: &[LayerId],
        tree: &SurfaceTree,
        caches: &mut FxHashMap<LayerId, ContentData>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<bool, RenderError> {
        use rayon::prelude::*;

        const MIN_CHILDREN: usize = 4;
        const MIN_COMMANDS: usize = 4096;

        enum ChildPlan<'a> {
            Parallel {
                layer: LayerId,
                commands: &'a [cherenkov::Command],
                transform: Affine,
                stream_rev: u64,
                was_replaced: bool,
            },
            Serial(LayerId),
        }

        if children.len() < MIN_CHILDREN
            || self.preparation.is_none()
            || self.mask_pending.is_some()
            || !self.anchor_scratch.links.is_empty()
            || !self.promoted.is_empty()
            || !self.opens.is_empty()
            || !glyphs.content.is_empty()
            || (self.clip.is_some() && !self.clip_covers_viewport())
        {
            return Ok(false);
        }
        let Some(open) = self.frame.open.as_ref() else {
            return Ok(false);
        };
        if open.pipeline != PipelineKind::SrcOver
            || open.image.is_some()
            || open.mask.is_some()
            || open.source.is_some()
        {
            return Ok(false);
        }
        let open_space = open.space;
        let maybe_coverage = open.maybe_coverage;
        let need_area = (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) == 0;

        // Zero-allocation pre-scan so small scenes (`k=1`, callgrind IR) take
        // the serial path without allocating job vectors or initializing the pool.
        let mut eligible_count = 0_usize;
        let mut total_commands = 0_usize;
        let mut has_non_glyph = !self.frame.compact_glyphs.is_active();
        for &child in children {
            if self.anchor_scratch.hidden.skips(child)
                || self.projects(child, tree)
                || self.local.is_some_and(|(root, _)| root == child)
            {
                continue;
            }
            let node = tree.layer(child);
            if node.clip.is_some()
                || node.filter.is_some()
                || node.opacity != 1.0
                || node.blend != cherenkov::BlendMode::Normal
                || node.blend_space.is_some_and(|s| s != open_space)
                || node.blends_within()
                || node.backdrop.is_some()
                || !node.children.is_empty()
            {
                continue;
            }
            if let Some(content) = caches.get(&child)
                && let Some(pic) = content.stream.as_ref()
                && content.storage.stream_polylines.is_empty()
            {
                eligible_count += 1;
                let cmds = pic.display_list().commands();
                total_commands += cmds.len();
                if !has_non_glyph {
                    has_non_glyph = cmds.iter().any(|cmd| {
                        !matches!(
                            cmd,
                            cherenkov::Command::Glyphs { .. }
                                | cherenkov::Command::BeginTransform { .. }
                                | cherenkov::Command::End
                        )
                    });
                }
            }
        }
        if eligible_count < MIN_CHILDREN || total_commands < MIN_COMMANDS || !has_non_glyph {
            return Ok(false);
        }
        let Some(pool) = self.preparation.and_then(super::PreparationPool::get) else {
            return Ok(false);
        };
        if self.frame.compact_glyphs.is_active() {
            self.frame.materialize_compact_glyphs();
        }

        let vis = self.is_surface_pass().then(|| self.visible_rect());
        let compute_first_sig = self.frame.instances.is_direct();
        let saved_exact = self.exact_transform;
        let saved_animating = self.animating;
        let frame_revision = self.frame.revision;
        let mut plans = Vec::with_capacity(children.len());
        for &child in children {
            if self.anchor_scratch.hidden.skips(child) {
                continue;
            }
            let node = tree.layer(child);
            let eligible = !self.projects(child, tree)
                && self.local.is_none_or(|(root, _)| root != child)
                && node.clip.is_none()
                && node.filter.is_none()
                && node.opacity == 1.0
                && node.blend == cherenkov::BlendMode::Normal
                && node.blend_space.is_none_or(|s| s == open_space)
                && !node.blends_within()
                && node.backdrop.is_none()
                && node.children.is_empty();
            if eligible
                && let Some(content) = caches.get(&child)
                && let Some(pic) = content.stream.as_ref()
                && content.storage.stream_polylines.is_empty()
            {
                let (_, exact_content_space) = self.placement(child, node, saved_exact);
                let animating = saved_animating || node.animating();
                let content_space = if animating {
                    cherenkov::snap_animating(exact_content_space)
                } else {
                    exact_content_space
                };
                let stream_rev = match content.stream_revision {
                    Some((rev, tf)) if !content.replaced_this_frame && tf == content_space => rev,
                    _ => frame_revision,
                };
                plans.push(ChildPlan::Parallel {
                    layer: child,
                    commands: pic.display_list().commands(),
                    transform: content_space,
                    stream_rev,
                    was_replaced: content.replaced_this_frame,
                });
            } else {
                plans.push(ChildPlan::Serial(child));
            }
        }

        // Oversubscribe 4x relative to hardware threads so Rayon work-stealing
        // balances heterogeneous P+E cores (e.g. Apple M4 4P+6E).
        let num_chunks = (pool.current_num_threads() * 4).min(plans.len()).max(1);
        let chunk_size = plans.len().div_ceil(num_chunks);
        let active_chunks = plans.len().div_ceil(chunk_size);
        let mut chunks = std::mem::take(&mut self.anchor_scratch.stream_chunks);
        if chunks.len() < active_chunks {
            chunks.resize_with(active_chunks, StreamWorkerChunk::default);
        }
        pool.install(|| {
            chunks[..active_chunks]
                .par_iter_mut()
                .zip(plans.par_chunks(chunk_size))
                .for_each(|(chunk, slice)| {
                    chunk.clear();
                    let est_cmds: usize = slice
                        .iter()
                        .map(|p| match p {
                            ChildPlan::Parallel { commands, .. } => commands.len(),
                            ChildPlan::Serial(_) => 0,
                        })
                        .sum();
                    chunk.instances.reserve(est_cmds);
                    chunk.commands.reserve(est_cmds);
                    chunk.entries.reserve(slice.len());
                    for plan in slice {
                        match *plan {
                            ChildPlan::Serial(layer) => {
                                chunk.entries.push(StreamChunkEntry::Fallback(layer));
                            }
                            ChildPlan::Parallel {
                                layer,
                                commands,
                                transform,
                                stream_rev,
                                was_replaced,
                            } => {
                                let inst_start = chunk.instances.len();
                                let cmd_start = chunk.commands.len();
                                let tier_start = chunk.tier_scratch.len();
                                if let Some(acc) = stream_layer_parallel_into(
                                    commands,
                                    transform,
                                    stream_rev,
                                    vis,
                                    maybe_coverage,
                                    need_area,
                                    compute_first_sig,
                                    &mut chunk.instances,
                                    &mut chunk.commands,
                                    &mut chunk.tier_scratch,
                                ) {
                                    chunk.entries.push(StreamChunkEntry::Streamed(StreamedMeta {
                                        layer,
                                        cmd_range: cmd_start..chunk.commands.len(),
                                        inst_range: inst_start..chunk.instances.len(),
                                        tier_range: tier_start..chunk.tier_scratch.len(),
                                        color_range: acc.color_range,
                                        vertex_flags: acc.vertex_flags,
                                        has_analytic_path: acc.has_analytic_path,
                                        has_opaque_interior: acc.has_opaque_interior,
                                        opaque_area: acc.opaque_area,
                                        transform,
                                        stream_rev,
                                        was_replaced,
                                    }));
                                } else {
                                    chunk.instances.truncate(inst_start);
                                    chunk.commands.truncate(cmd_start);
                                    chunk.tier_scratch.truncate(tier_start);
                                    chunk.entries.push(StreamChunkEntry::Fallback(layer));
                                }
                            }
                        }
                    }
                });
        });

        let active = &chunks[..active_chunks];
        let total_insts: usize = active.iter().map(|c| c.instances.len()).sum();
        let total_cmds: usize = active.iter().map(|c| c.commands.len()).sum();
        check_instance_bound(self.frame.instances.len() + total_insts);
        self.frame.instances.reserve(total_insts);
        self.frame.commands.reserve(total_cmds);

        let all_streamed = active.iter().all(|chunk| {
            chunk
                .entries
                .iter()
                .all(|e| matches!(e, StreamChunkEntry::Streamed(_)))
        });

        if all_streamed {
            if total_insts > 0 {
                if let Some(open) = self.frame.open.as_ref()
                    && open.variant != ShaderVariant::Simple
                {
                    self.end_segment();
                    if let Some(open) = &mut self.frame.open {
                        open.variant = ShaderVariant::Simple;
                    }
                }
                if let Some(first) = active.iter().find_map(|chunk| chunk.instances.first()) {
                    self.frame.instances.capture_first_from(first);
                }
            }
            let base_inst = self.frame.instances.len();
            let base_cmd = self.frame.commands.len();
            let mut inst_spare = &mut self.frame.instances.spare_capacity_mut()[..total_insts];
            let mut cmd_spare = &mut self.frame.commands.spare_capacity_mut()[..total_cmds];
            let mut merge_jobs = Vec::with_capacity(active_chunks);
            let mut inst_cursor = base_inst;
            for chunk in active {
                let (dst_inst, rest_inst) = inst_spare.split_at_mut(chunk.instances.len());
                inst_spare = rest_inst;
                let (dst_cmd, rest_cmd) = cmd_spare.split_at_mut(chunk.commands.len());
                cmd_spare = rest_cmd;
                merge_jobs.push((dst_inst, dst_cmd, inst_cursor));
                inst_cursor += chunk.instances.len();
            }
            pool.install(|| {
                merge_jobs
                    .into_par_iter()
                    .zip(chunks[..active_chunks].par_iter_mut())
                    .for_each(|((dst_inst, dst_cmd, inst_shift), chunk)| {
                        let src_inst: &[Instance] = &chunk.instances;
                        if !src_inst.is_empty() {
                            // SAFETY: `dst_inst.len() == src_inst.len()` and chunks own disjoint slices.
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    src_inst.as_ptr(),
                                    dst_inst.as_mut_ptr().cast::<Instance>(),
                                    src_inst.len(),
                                );
                            }
                        }
                        for (dst, cmd) in dst_cmd.iter_mut().zip(&chunk.commands) {
                            dst.write(super::damage::Command {
                                instances_end: cmd.instances_end + inst_shift,
                                revision: cmd.revision,
                                bounds: cmd.bounds,
                                first_sig: cmd.first_sig,
                            });
                        }
                    });
            });
            // SAFETY: every element in the reserved tail was initialized by the parallel copy above.
            unsafe {
                self.frame.instances.set_len(base_inst + total_insts);
                self.frame.commands.set_len(base_cmd + total_cmds);
            }

            let mut run_color = super::present::ColorRange::Standard;
            let mut run_flags = 0_u8;
            let mut run_analytic = false;
            let mut run_opaque = false;
            let mut run_area = 0.0_f32;
            let mut chunk_inst_base = base_inst;
            let mut chunk_cmd_base = base_cmd;
            for chunk in &chunks[..active_chunks] {
                if maybe_coverage {
                    for promo in &chunk.tier_scratch {
                        self.frame.tier_scratch.push(TierPromotion {
                            src_index: instance_index(promo.src_index as usize + chunk_inst_base),
                            ..*promo
                        });
                    }
                }
                for entry in &chunk.entries {
                    let StreamChunkEntry::Streamed(meta) = entry else {
                        unreachable!()
                    };
                    run_color = run_color.max(meta.color_range);
                    run_flags |= meta.vertex_flags;
                    run_analytic |= meta.has_analytic_path;
                    run_opaque |= meta.has_opaque_interior;
                    run_area += meta.opaque_area;
                    self.frame
                        .command_sources
                        .push(super::damage::CommandSource {
                            commands: (chunk_cmd_base + meta.cmd_range.start)
                                ..(chunk_cmd_base + meta.cmd_range.end),
                            instances: (chunk_inst_base + meta.inst_range.start)
                                ..(chunk_inst_base + meta.inst_range.end),
                            first_op: 0,
                            root: self.root_target,
                            layer: meta.layer,
                            mask_epoch: None,
                        });
                    if let Some(content) = caches.get_mut(&meta.layer) {
                        content.replaced_this_frame = false;
                        if meta.was_replaced {
                            content.replace_streak = content.replace_streak.saturating_add(1);
                        } else {
                            content.replace_streak = 0;
                        }
                        content.last_transform = Some(meta.transform);
                        content.stream_revision = Some((meta.stream_rev, meta.transform));
                        content.range = Some(meta.color_range);
                    }
                    self.layers_composed += 1;
                }
                chunk_inst_base += chunk.instances.len();
                chunk_cmd_base += chunk.commands.len();
            }
            if let Some(open) = &mut self.frame.open {
                if open.color_range != super::present::ColorRange::HighDynamicRange {
                    open.color_range = open.color_range.max(run_color);
                }
                open.vertex_flags |= run_flags;
                open.has_analytic_path |= run_analytic;
                open.has_opaque_interior |= run_opaque;
                if (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN)) == 0 {
                    open.opaque_area += run_area;
                }
            }
        } else {
            for chunk in &chunks[..active_chunks] {
                let mut idx = 0;
                while idx < chunk.entries.len() {
                    match &chunk.entries[idx] {
                        StreamChunkEntry::Fallback(layer) => {
                            self.layer(*layer, tree, caches, glyphs)?;
                            idx += 1;
                        }
                        StreamChunkEntry::Streamed(_) => {
                            let run_start = idx;
                            while idx < chunk.entries.len()
                                && matches!(chunk.entries[idx], StreamChunkEntry::Streamed(_))
                            {
                                idx += 1;
                            }
                            let StreamChunkEntry::Streamed(first_meta) = &chunk.entries[run_start]
                            else {
                                unreachable!()
                            };
                            let StreamChunkEntry::Streamed(last_meta) = &chunk.entries[idx - 1]
                            else {
                                unreachable!()
                            };
                            let local_inst_start = first_meta.inst_range.start;
                            let local_inst_end = last_meta.inst_range.end;
                            let local_cmd_start = first_meta.cmd_range.start;
                            let local_cmd_end = last_meta.cmd_range.end;
                            let local_tier_start = first_meta.tier_range.start;
                            let local_tier_end = last_meta.tier_range.end;
                            let inst_slice = &chunk.instances[local_inst_start..local_inst_end];
                            if !inst_slice.is_empty()
                                && let Some(open) = self.frame.open.as_ref()
                                && open.variant != ShaderVariant::Simple
                            {
                                self.end_segment();
                                if let Some(open) = &mut self.frame.open {
                                    open.variant = ShaderVariant::Simple;
                                }
                            }
                            let base_inst = self.frame.instances.len();
                            let base_cmd = self.frame.commands.len();
                            self.frame.instances.extend_from_slice(inst_slice);
                            let inst_shift = base_inst - local_inst_start;
                            for cmd in &chunk.commands[local_cmd_start..local_cmd_end] {
                                self.frame.commands.push(super::damage::Command {
                                    instances_end: cmd.instances_end + inst_shift,
                                    revision: cmd.revision,
                                    bounds: cmd.bounds,
                                    first_sig: cmd.first_sig,
                                });
                            }
                            if self.frame.open.as_ref().is_some_and(|o| o.maybe_coverage) {
                                for promo in &chunk.tier_scratch[local_tier_start..local_tier_end] {
                                    self.frame.tier_scratch.push(TierPromotion {
                                        src_index: instance_index(
                                            promo.src_index as usize + inst_shift,
                                        ),
                                        ..*promo
                                    });
                                }
                            }
                            let mut run_color = super::present::ColorRange::Standard;
                            let mut run_flags = 0_u8;
                            let mut run_analytic = false;
                            let mut run_opaque = false;
                            let mut run_area = 0.0_f32;
                            for entry in &chunk.entries[run_start..idx] {
                                let StreamChunkEntry::Streamed(meta) = entry else {
                                    unreachable!()
                                };
                                run_color = run_color.max(meta.color_range);
                                run_flags |= meta.vertex_flags;
                                run_analytic |= meta.has_analytic_path;
                                run_opaque |= meta.has_opaque_interior;
                                run_area += meta.opaque_area;
                                self.frame
                                    .command_sources
                                    .push(super::damage::CommandSource {
                                        commands: (base_cmd
                                            + (meta.cmd_range.start - local_cmd_start))
                                            ..(base_cmd + (meta.cmd_range.end - local_cmd_start)),
                                        instances: (meta.inst_range.start + inst_shift)
                                            ..(meta.inst_range.end + inst_shift),
                                        first_op: 0,
                                        root: self.root_target,
                                        layer: meta.layer,
                                        mask_epoch: None,
                                    });
                                if let Some(content) = caches.get_mut(&meta.layer) {
                                    content.replaced_this_frame = false;
                                    if meta.was_replaced {
                                        content.replace_streak =
                                            content.replace_streak.saturating_add(1);
                                    } else {
                                        content.replace_streak = 0;
                                    }
                                    content.last_transform = Some(meta.transform);
                                    content.stream_revision =
                                        Some((meta.stream_rev, meta.transform));
                                    content.range = Some(meta.color_range);
                                }
                                self.layers_composed += 1;
                            }
                            if let Some(open) = &mut self.frame.open {
                                if open.color_range != super::present::ColorRange::HighDynamicRange
                                {
                                    open.color_range = open.color_range.max(run_color);
                                }
                                open.vertex_flags |= run_flags;
                                open.has_analytic_path |= run_analytic;
                                open.has_opaque_interior |= run_opaque;
                                if (open.vertex_flags & (OPEN_HAS_GPU_PATH | OPEN_HAS_OPAQUE_SPAN))
                                    == 0
                                {
                                    open.opaque_area += run_area;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.anchor_scratch.stream_chunks = chunks;
        Ok(true)
    }

    /// Single-pass `f32` streaming decomposition of an open opaque solid
    /// `SrcOver` undashed miter-joined straight polyline (`2..=N` vertices)
    /// directly from `&[PathEl]` into `KIND_CONVEX` instances.
    ///
    /// For polylines with at least `STREAM_POLYLINE_CACHE_MIN_ELEMENTS`
    /// elements under an orientation-preserving similarity transform, caches
    /// the transform-invariant local decomposition in `cache` and re-projects
    /// it in `f32` without re-running `sqrt`/join classification per frame.
    #[inline]
    #[expect(
        clippy::float_cmp,
        reason = "exact unit-opacity check for opaque polyline fast path"
    )]
    fn try_emit_streaming_opaque_polyline(
        &mut self,
        elements: &Arc<[PathEl]>,
        stroke: &kurbo::Stroke,
        color: [f32; 4],
        st: &StreamTransform,
        visible_rect: Option<Rect>,
        cache: &mut Vec<CachedStreamPolyline>,
    ) -> bool {
        if color[3] != 1.0 {
            return false;
        }
        let Some(scale) = st.iso_scale else {
            return false;
        };
        let mut work_inst = self.base(KIND_CONVEX, [0.0; 8], self.clip);
        work_inst.color = color;
        work_inst.meta[1] = PAINT_SOLID;
        let first_inst = self.frame.instances.len();
        let hw = stroke.width * 0.5;
        #[expect(
            clippy::suboptimal_flops,
            reason = "avoid libm fma call on baseline x86-64 in streaming polyline fast path"
        )]
        let can_cache = elements.len() >= STREAM_POLYLINE_CACHE_MIN_ELEMENTS
            && (st.coeffs[0] * st.coeffs[3] - st.coeffs[1] * st.coeffs[2]) > 0.0
            && (0.01..=100.0).contains(&scale)
            && hw.is_finite()
            && hw > 0.0
            && hw < 16.0
            && (hw * scale) < 16.0
            && stroke.dash_pattern.is_empty()
            && matches!(stroke.join, kurbo::Join::Miter)
            && stroke.miter_limit.is_finite()
            && stroke.miter_limit >= 0.0
            && !matches!(elements.last(), Some(PathEl::ClosePath));
        let cached = if can_cache {
            emit_cached_stream_polyline(
                elements,
                stroke,
                st.coeffs,
                st.axis_aligned,
                scale,
                visible_rect,
                &work_inst,
                &mut self.frame.instances,
                cache,
            )
        } else {
            None
        };
        let Some(bounds) = cached.or_else(|| {
            emit_streaming_opaque_polyline_into(
                elements,
                stroke,
                st.coeffs,
                st.axis_aligned,
                scale,
                visible_rect,
                &work_inst,
                &mut self.frame.instances,
            )
        }) else {
            return false;
        };
        if self.frame.instances.len() > first_inst {
            self.set_variant(&work_inst);
            self.record_instance_kind(&work_inst);
            if self.clip.is_none() {
                self.command_bounds = bounds;
            }
            check_instance_bound(self.frame.instances.len());
            if let Some(pending) = self.mask_pending {
                self.mask_patches
                    .extend((first_inst..self.frame.instances.len()).map(|idx| {
                        (
                            u32::try_from(idx).expect("instance count fits u32"),
                            pending,
                        )
                    }));
            }
        }
        true
    }

    /// Streams a single-subpath opaque solid `SrcOver` undashed straight
    /// polyline beyond `Op::Polyline`'s inline 8-vertex bound directly into
    /// disjoint analytic `KIND_CONVEX` pieces, bypassing `stroke::prepare` and
    /// the GPU compute coverage arena with zero per-vertex heap allocations.
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        reason = "validates single-subpath polyline, culls bounds, and streams directly into KIND_CONVEX"
    )]
    fn try_emit_long_opaque_polyline(&mut self, op: &Op, source: &cherenkov::DisplayList) -> bool {
        let Op::Path {
            local,
            outline,
            paint,
            complexity,
            ..
        } = op
        else {
            return false;
        };
        if !complexity.straight_polyline_candidate(MAX_ANALYTIC_POLYLINE_ELEMENTS) {
            return false;
        }
        let ResolvedPaint::Solid(color) = paint else {
            return false;
        };
        if (color[3] - 1.0).abs() != 0.0
            || !self
                .frame
                .open
                .as_ref()
                .is_some_and(|o| o.pipeline == PipelineKind::SrcOver)
        {
            return false;
        }
        let OutlineRef::Stroke {
            shape: ShapeData::Path { elements, .. },
            stroke,
        } = outline.get(source)
        else {
            return false;
        };
        let hw = stroke.width * 0.5;
        if !stroke.dash_pattern.is_empty()
            || !hw.is_finite()
            || hw <= 0.0
            || !stroke.miter_limit.is_finite()
            || stroke.miter_limit < 0.0
        {
            return false;
        }
        let raster = self.transform * *local;
        let Some(scale) = isotropic_scale(raster) else {
            return false;
        };
        let dev_hw = hw * scale;
        if !dev_hw.is_finite()
            || dev_hw <= 0.0
            || (matches!(stroke.join, kurbo::Join::Round) && dev_hw < 0.5)
        {
            return false;
        }
        let Some(&PathEl::MoveTo(first_pt)) = elements.first() else {
            return false;
        };
        let first_dp = raster * first_pt;
        if !first_dp.x.is_finite() || !first_dp.y.is_finite() {
            return false;
        }
        let mut prev_dp = first_dp;
        let mut min_x = first_dp.x;
        let mut min_y = first_dp.y;
        let mut max_x = first_dp.x;
        let mut max_y = first_dp.y;
        let mut closed = false;
        self.anchor_scratch.polyline_segs.clear();
        self.anchor_scratch
            .polyline_segs
            .reserve(elements.len().saturating_sub(1));
        for &el in &elements[1..] {
            if closed {
                return false;
            }
            match el {
                PathEl::LineTo(p) => {
                    let dp = raster * p;
                    if !dp.x.is_finite() || !dp.y.is_finite() {
                        return false;
                    }
                    let ab = dp - prev_dp;
                    let len2 = ab.hypot2();
                    if !len2.is_finite() {
                        return false;
                    }
                    if len2 <= 1e-8 {
                        continue;
                    }
                    let len = len2.sqrt();
                    let inv_len = len.recip();
                    self.anchor_scratch.polyline_segs.push(PolylineSeg {
                        a: prev_dp,
                        b: dp,
                        t: Vec2::new(ab.x * inv_len, ab.y * inv_len),
                        len,
                    });
                    prev_dp = dp;
                    min_x = min_x.min(dp.x);
                    min_y = min_y.min(dp.y);
                    max_x = max_x.max(dp.x);
                    max_y = max_y.max(dp.y);
                }
                PathEl::ClosePath => {
                    closed = true;
                }
                PathEl::MoveTo(_) | PathEl::QuadTo(..) | PathEl::CurveTo(..) => return false,
            }
        }
        if closed {
            let ab = first_dp - prev_dp;
            let len2 = ab.hypot2();
            if !len2.is_finite() {
                return false;
            }
            if len2 > 1e-8 {
                let len = len2.sqrt();
                let inv_len = len.recip();
                self.anchor_scratch.polyline_segs.push(PolylineSeg {
                    a: prev_dp,
                    b: first_dp,
                    t: Vec2::new(ab.x * inv_len, ab.y * inv_len),
                    len,
                });
            }
            if self.anchor_scratch.polyline_segs.len() < 3 {
                return false;
            }
        } else if self.anchor_scratch.polyline_segs.is_empty() {
            return false;
        }
        let num_segs = self.anchor_scratch.polyline_segs.len();
        let cull_pad = dev_hw
            * if matches!(stroke.join, kurbo::Join::Miter) {
                stroke.miter_limit.max(std::f64::consts::SQRT_2)
            } else if !closed
                && (matches!(stroke.start_cap, kurbo::Cap::Square)
                    || matches!(stroke.end_cap, kurbo::Cap::Square))
            {
                std::f64::consts::SQRT_2
            } else {
                1.0
            };
        let x0 = (min_x - cull_pad - 1.5).floor();
        let y0 = (min_y - cull_pad - 1.5).floor();
        let x1 = (max_x + cull_pad + 1.5).ceil();
        let y1 = (max_y + cull_pad + 1.5).ceil();
        let mut cull_rect = None;
        if self.is_surface_pass() {
            let vis = self.visible_rect();
            if Rect::new(x0, y0, x1, y1).intersect(vis).is_zero_area() {
                return true;
            }
            if x0 < vis.x0 || y0 < vis.y0 || x1 > vis.x1 || y1 > vis.y1 {
                cull_rect = Some(vis.inflate(cull_pad + 1.5, cull_pad + 1.5));
            }
        }
        // Keep well within MAX_PASS_INSTANCES (worst case: 1 segment + 1 join +
        // 2 bisector quads per segment + 2 standalone round caps).
        if self.frame.instances.len() + num_segs * 4 + 2 > MAX_PASS_INSTANCES {
            return false;
        }
        if self.clip.is_none() {
            self.command_bounds = [f32_f64(x0), f32_f64(y0), f32_f64(x1), f32_f64(y1)];
        }
        let mut convex_tpl = self.base(KIND_CONVEX, affine(raster), self.clip);
        convex_tpl.color = *color;
        convex_tpl.meta[1] = PAINT_SOLID;
        let segs = std::mem::take(&mut self.anchor_scratch.polyline_segs);
        let ok = self.emit_opaque_convex_polyline_segs(
            &segs,
            closed,
            dev_hw,
            stroke.miter_limit,
            stroke.start_cap,
            stroke.end_cap,
            stroke.join,
            &convex_tpl,
            cull_rect,
        );
        self.anchor_scratch.polyline_segs = segs;
        ok
    }

    /// Decomposes an opaque solid `SrcOver` undashed polyline into disjoint
    /// analytic `KIND_CONVEX` pieces (oriented segment quads, bevel/miter join
    /// wedges, and half-plane-clipped round caps/joins) so every piece runs on
    /// the register-light `fs_partial_analytic` pipeline with zero `KIND_POLYLINE`
    /// loop overhead. Returns `false` if a sub-pixel round join requires falling
    /// back to `KIND_POLYLINE`.
    #[expect(
        clippy::too_many_arguments,
        reason = "thin adapter over emit_opaque_convex_polyline_segs for inline Op::Polyline"
    )]
    fn emit_opaque_convex_polyline(
        &mut self,
        dev: &[Point; 8],
        n: usize,
        closed: bool,
        tangents: &[Vec2; 8],
        seg_lens: &[f64; 8],
        dev_hw: f64,
        miter_limit: f64,
        start_cap: kurbo::Cap,
        end_cap: kurbo::Cap,
        join: kurbo::Join,
        template: &Instance,
    ) -> bool {
        let num_segs = if closed { n } else { n - 1 };
        let mut segs = [PolylineSeg {
            a: Point::ZERO,
            b: Point::ZERO,
            t: Vec2::ZERO,
            len: 0.0,
        }; 8];
        for k in 0..num_segs {
            let next = if k + 1 == n { 0 } else { k + 1 };
            segs[k] = PolylineSeg {
                a: dev[k],
                b: dev[next],
                t: tangents[k],
                len: seg_lens[k],
            };
        }
        self.emit_opaque_convex_polyline_segs(
            &segs[..num_segs],
            closed,
            dev_hw,
            miter_limit,
            start_cap,
            end_cap,
            join,
            template,
            None,
        )
    }

    /// Emits `segs` into `self.frame.instances`, parallelizing across
    /// `self.preparation` in work-stealing 256-segment chunks when `segs.len() >= 512`.
    #[expect(
        clippy::too_many_arguments,
        reason = "shared entry point for inline and long opaque convex polylines"
    )]
    fn emit_opaque_convex_polyline_segs(
        &mut self,
        segs: &[PolylineSeg],
        closed: bool,
        dev_hw: f64,
        miter_limit: f64,
        start_cap: kurbo::Cap,
        end_cap: kurbo::Cap,
        join: kurbo::Join,
        template: &Instance,
        cull_rect: Option<Rect>,
    ) -> bool {
        if segs.is_empty() || (matches!(join, kurbo::Join::Round) && dev_hw < 0.5) {
            return false;
        }
        let num_segs = segs.len();
        self.set_variant(template);
        self.record_instance_kind(template);
        let first = self.frame.instances.len();
        let est_total = num_segs * 2 + (num_segs >> 2) + 4;
        check_instance_bound(first + num_segs * 2);

        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let has_opaque_polygon = if num_segs >= 8192
            && let Some(pool) = self.preparation.and_then(super::PreparationPool::get)
        {
            use rayon::prelude::*;
            const CHUNK_SEGS: usize = 2048;
            let num_chunks = num_segs.div_ceil(CHUNK_SEGS);
            let chunks: Vec<(InstanceBuf, bool)> = pool.install(|| {
                (0..num_chunks)
                    .into_par_iter()
                    .map(|ci| {
                        let start = ci * CHUNK_SEGS;
                        let end = (start + CHUNK_SEGS).min(num_segs);
                        let mut out = InstanceBuf::with_capacity((end - start) * 2 + 4);
                        let poly = emit_opaque_convex_polyline_slice(
                            segs,
                            start..end,
                            closed,
                            dev_hw,
                            miter_limit,
                            start_cap,
                            end_cap,
                            join,
                            template,
                            cull_rect,
                            &mut out,
                        );
                        (out, poly)
                    })
                    .collect()
            });
            let total: usize = chunks.iter().map(|(v, _)| v.len()).sum();
            self.frame.instances.reserve(total);
            let mut any_poly = false;
            for (chunk, poly) in chunks {
                any_poly |= poly;
                self.frame.instances.extend_from_slice(&chunk);
            }
            any_poly
        } else {
            self.frame.instances.reserve_hint(est_total);
            emit_opaque_convex_polyline_slice(
                segs,
                0..num_segs,
                closed,
                dev_hw,
                miter_limit,
                start_cap,
                end_cap,
                join,
                template,
                cull_rect,
                &mut self.frame.instances,
            )
        };
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        let has_opaque_polygon = {
            self.frame.instances.reserve_hint(est_total);
            emit_opaque_convex_polyline_slice(
                segs,
                0..num_segs,
                closed,
                dev_hw,
                miter_limit,
                start_cap,
                end_cap,
                join,
                template,
                cull_rect,
                &mut self.frame.instances,
            )
        };

        if has_opaque_polygon && let Some(open) = &mut self.frame.open {
            open.vertex_flags |= PASS_OPAQUE_POLYGON;
        }
        check_instance_bound(self.frame.instances.len());
        if let Some(pending) = self.mask_pending {
            self.mask_patches.extend(
                (first..self.frame.instances.len())
                    .map(|i| (u32::try_from(i).expect("instance count fits u32"), pending)),
            );
        }
        true
    }
}

/// Pure slice-range convex decomposition of an opaque solid `SrcOver` undashed
/// straight polyline. Every segment `k` in `range` depends only on
/// `(segs[k-1], segs[k], segs[k+1])`, so chunked execution produces
/// bit-for-bit identical output to a single sequential sweep.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "exact bit-for-bit vertex-snapped convex decomposition of opaque polylines"
)]
fn emit_opaque_convex_polyline_slice(
    segs: &[PolylineSeg],
    range: Range<usize>,
    closed: bool,
    dev_hw: f64,
    miter_limit: f64,
    start_cap: kurbo::Cap,
    end_cap: kurbo::Cap,
    join: kurbo::Join,
    template: &Instance,
    cull_rect: Option<Rect>,
    instances: &mut InstanceBuf,
) -> bool {
    let num_segs = segs.len();
    let start_round = !closed && matches!(start_cap, kurbo::Cap::Round);
    let end_round = !closed && matches!(end_cap, kurbo::Cap::Round);
    let check_seg_inset = dev_hw >= 4.0;
    let check_join_inset = dev_hw >= 6.0;
    let ml2 = miter_limit * miter_limit;
    let seg_outside = |s: PolylineSeg| -> bool {
        cull_rect.is_some_and(|r| {
            (s.a.x < r.x0 && s.b.x < r.x0)
                || (s.a.x > r.x1 && s.b.x > r.x1)
                || (s.a.y < r.y0 && s.b.y < r.y0)
                || (s.a.y > r.y1 && s.b.y > r.y1)
        })
    };

    let emit_oriented_quad =
        |instances: &mut InstanceBuf, inst: &mut Instance, verts: [Point; 4], mask: u8| {
            let edge = verts[1] - verts[0];
            let len = edge.hypot();
            if len <= 1e-6 {
                return;
            }
            let tan = edge * len.recip();
            let nor = Vec2::new(-tan.y, tan.x);
            let mut u_lo = 0.0_f64;
            let mut u_hi = len;
            let mut v_lo = 0.0_f64;
            let mut v_hi = 0.0_f64;
            for &pt in &verts[1..] {
                let delta = pt - verts[0];
                let proj_u = delta.dot(tan);
                let proj_v = delta.dot(nor);
                u_lo = u_lo.min(proj_u);
                u_hi = u_hi.max(proj_u);
                v_lo = v_lo.min(proj_v);
                v_hi = v_hi.max(proj_v);
            }
            pack_device_quad(inst, &verts);
            inst.bounds = [
                f32_f64(u_lo - 1.5),
                f32_f64(v_lo - 1.5),
                f32_f64(u_hi + 1.5),
                f32_f64(v_hi + 1.5),
            ];
            let inset_ok = check_seg_inset && len > 2.0 && convex_hull_flags(&verts, true).0;
            let flags: u16 = u16::from(inset_ok) | (u16::from(mask) << 1) | 512;
            inst.uv[0] = 4.0;
            inst.uv[1] = f32::from(flags);
            instances.push(*inst);
        };

    let mut has_opaque_polygon = false;
    let emit_join = |instances: &mut InstanceBuf,
                     inst: &mut Instance,
                     has_opaque_poly: &mut bool,
                     prev: PolylineSeg,
                     prev_is_open_start: bool,
                     cur: PolylineSeg,
                     cur_is_open_end: bool,
                     j_kind: PolylineJoin| {
        let (left_turn, foldback, cos_a, bisect_u_cut, retract_inner) = match j_kind {
            PolylineJoin::Collinear | PolylineJoin::FusedMiter { .. } => return,
            PolylineJoin::Retract {
                left_turn,
                cos_a,
                inner,
                ..
            } => (left_turn, false, cos_a, None, Some(inner)),
            PolylineJoin::Bisect {
                left_turn,
                foldback,
                cos_a,
                u_cut,
            } => (left_turn, foldback, cos_a, Some(u_cut), None),
        };
        let t0 = prev.t;
        let t1 = cur.t;
        let sgn = if left_turn { -1.0 } else { 1.0 };
        let n0 = Vec2::new(-t0.y, t0.x);
        let n1 = Vec2::new(-t1.y, t1.x);
        let o0 = n0 * sgn;
        let o1 = n1 * sgn;
        let mut bisect_shift = None;
        if let Some(u_cut) = bisect_u_cut {
            let sum = -t0 + t1;
            let sum_len = sum.hypot();
            let b_in = if sum_len > 1e-9 {
                sum * sum_len.recip()
            } else {
                -t0
            };
            let cos_phi = (-t0).dot(b_in).max(1e-6);
            let p_end = cur.a + b_in * (u_cut / cos_phi);
            let c0 = cur.a - t0 * u_cut;
            let c1 = cur.a + t1 * u_cut;
            let b0 = cur.a + o0 * dev_hw;
            let a0 = c0 + o0 * dev_hw;
            let b1 = cur.a + o1 * dev_hw;
            let a1 = c1 + o1 * dev_hw;
            // For non-round joins on hairpins, pulling the segment/join
            // seam back by `s_cap` along both segments lets the join
            // polygon carry both outer segment edges around `b0` and `b1`,
            // eliminating the acute bevel needle leak past `b0`/`b1`.
            let (j_seam, b0_seam, b1_seam) = if matches!(join, kurbo::Join::Round) {
                (cur.a, b0, b1)
            } else {
                let s_cap = (u_cut * 0.5).min(dev_hw.max(2.0));
                let js = cur.a + b_in * (s_cap / cos_phi);
                let b0s = b0 - t0 * s_cap;
                let b1s = b1 + t1 * s_cap;
                bisect_shift = Some((js, b0s, b1s));
                (js, b0s, b1s)
            };
            let prev_cut_hard = prev.len - u_cut > 1e-6
                || !prev_is_open_start
                || !matches!(start_cap, kurbo::Cap::Butt);
            let j_cut_hard =
                cur.len - u_cut > 1e-6 || !cur_is_open_end || !matches!(end_cap, kurbo::Cap::Butt);
            let (v_prev, m_prev, v_j, m_j) = if left_turn {
                (
                    [a0, b0_seam, j_seam, p_end],
                    (1 << 1) | (1 << 2) | (u8::from(prev_cut_hard) << 3),
                    [b1_seam, a1, p_end, j_seam],
                    (u8::from(j_cut_hard) << 1) | (1 << 2) | (1 << 3),
                )
            } else {
                (
                    [b0_seam, a0, p_end, j_seam],
                    (u8::from(prev_cut_hard) << 1) | (1 << 2) | (1 << 3),
                    [a1, b1_seam, j_seam, p_end],
                    (1 << 1) | (1 << 2) | (u8::from(j_cut_hard) << 3),
                )
            };
            emit_oriented_quad(instances, inst, v_prev, m_prev);
            emit_oriented_quad(instances, inst, v_j, m_j);
            if foldback && matches!(join, kurbo::Join::Round) {
                let c = cur.a;
                let pad = dev_hw + 1.5;
                let (first_b, second_b) = if left_turn { (b1, b0) } else { (b0, b1) };
                pack_device_quad(inst, &[c, Point::new(dev_hw, 0.0), first_b, second_b]);
                inst.bounds = [
                    f32_f64((c.x - pad).floor()),
                    f32_f64((c.y - pad).floor()),
                    f32_f64((c.x + pad).ceil()),
                    f32_f64((c.y + pad).ceil()),
                ];
                inst.uv[0] = 1.0;
                inst.uv[1] = 0.0;
                instances.push(*inst);
                return;
            }
        }
        let inv = if foldback {
            0.0
        } else {
            dev_hw / (1.0 + cos_a)
        };
        let (inner, b0, b1) = retract_inner.map_or_else(
            || (cur.a, cur.a + o0 * dev_hw, cur.a + o1 * dev_hw),
            |inner| {
                if left_turn {
                    (
                        inner,
                        prev.a + prev.t * prev.len - n0 * dev_hw,
                        cur.a - n1 * dev_hw,
                    )
                } else {
                    (
                        inner,
                        prev.a + prev.t * prev.len + n0 * dev_hw,
                        cur.a + n1 * dev_hw,
                    )
                }
            },
        );
        if matches!(join, kurbo::Join::Round) {
            let (first_b, second_b) = if left_turn { (b0, b1) } else { (b1, b0) };
            let verts = [cur.a, Point::new(dev_hw, 0.0), inner, first_b, second_b];
            pack_device_vertices(inst, &verts);
            let pad = dev_hw + 1.5;
            let x0 = (cur.a.x - pad).min(inner.x - 1.5).floor();
            let y0 = (cur.a.y - pad).min(inner.y - 1.5).floor();
            let x1 = (cur.a.x + pad).max(inner.x + 1.5).ceil();
            let y1 = (cur.a.y + pad).max(inner.y + 1.5).ceil();
            inst.bounds = [f32_f64(x0), f32_f64(y0), f32_f64(x1), f32_f64(y1)];
            inst.uv[0] = 2.0;
            inst.uv[1] = 0.0;
            instances.push(*inst);
            inst.inner = template.inner;
            return;
        }
        if foldback || matches!(join, kurbo::Join::Bevel) || 2.0 > ml2 * (1.0 + cos_a) {
            if let Some((js, b0s, b1s)) = bisect_shift {
                let verts = if left_turn {
                    [js, b0s, b0, b1, b1s]
                } else {
                    [js, b1s, b1, b0, b0s]
                };
                pack_device_vertices(inst, &verts);
                let (mut x0, mut y0, mut x1, mut y1) =
                    (verts[0].x, verts[0].y, verts[0].x, verts[0].y);
                for &p in &verts[1..] {
                    x0 = x0.min(p.x);
                    y0 = y0.min(p.y);
                    x1 = x1.max(p.x);
                    y1 = y1.max(p.y);
                }
                inst.bounds = [
                    f32_f64((x0 - 1.5).floor()),
                    f32_f64((y0 - 1.5).floor()),
                    f32_f64((x1 + 1.5).ceil()),
                    f32_f64((y1 + 1.5).ceil()),
                ];
                let inset_ok = !foldback
                    && check_join_inset
                    && (b1 - b0).hypot2() > 4.0
                    && convex_hull_flags(&verts, true).0;
                if inset_ok {
                    *has_opaque_poly = true;
                }
                let mask: u16 = (1 << 0) | (1 << 4);
                inst.uv[0] = 5.0;
                inst.uv[1] = f32::from(u16::from(inset_ok) | (mask << 1));
                instances.push(*inst);
                inst.inner = template.inner;
            } else {
                let verts = if left_turn {
                    [inner, b0, b1]
                } else {
                    [inner, b1, b0]
                };
                pack_device_tri(inst, &verts);
                let x0 = verts[0].x.min(verts[1].x).min(verts[2].x);
                let y0 = verts[0].y.min(verts[1].y).min(verts[2].y);
                let x1 = verts[0].x.max(verts[1].x).max(verts[2].x);
                let y1 = verts[0].y.max(verts[1].y).max(verts[2].y);
                inst.bounds = [
                    f32_f64((x0 - 1.5).floor()),
                    f32_f64((y0 - 1.5).floor()),
                    f32_f64((x1 + 1.5).ceil()),
                    f32_f64((y1 + 1.5).ceil()),
                ];
                let inset_ok = !foldback
                    && check_join_inset
                    && (b1 - b0).hypot2() > 4.0
                    && convex_hull_flags(&verts, true).0;
                let mask: u16 = (1 << 0) | (1 << 2);
                inst.uv[0] = 3.0;
                inst.uv[1] = f32::from(u16::from(inset_ok) | (mask << 1));
                instances.push(*inst);
            }
        } else {
            let miter = cur.a + (o0 + o1) * inv;
            let (verts, mask): ([Point; 4], u16) = if let Some((js, b0s, b1s)) = bisect_shift {
                // `b0` lies strictly on `b0s -> miter` and `b1` on
                // `miter -> b1s`; omitting the collinear vertices
                // prevents `convex_eval` from multiplying the same
                // outer edge's AA coverage twice.
                let v = if left_turn {
                    [js, b0s, miter, b1s]
                } else {
                    [js, b1s, miter, b0s]
                };
                (v, (1 << 0) | (1 << 3))
            } else {
                let v = if left_turn {
                    [inner, b0, miter, b1]
                } else {
                    [inner, b1, miter, b0]
                };
                (v, (1 << 0) | (1 << 3))
            };
            pack_device_quad(inst, &verts);
            let x0 = verts[0].x.min(verts[1].x).min(verts[2].x).min(verts[3].x);
            let y0 = verts[0].y.min(verts[1].y).min(verts[2].y).min(verts[3].y);
            let x1 = verts[0].x.max(verts[1].x).max(verts[2].x).max(verts[3].x);
            let y1 = verts[0].y.max(verts[1].y).max(verts[2].y).max(verts[3].y);
            inst.bounds = [
                f32_f64((x0 - 1.5).floor()),
                f32_f64((y0 - 1.5).floor()),
                f32_f64((x1 + 1.5).ceil()),
                f32_f64((y1 + 1.5).ceil()),
            ];
            let inset_ok =
                check_join_inset && (b1 - b0).hypot2() > 4.0 && convex_hull_flags(&verts, true).0;
            inst.uv[0] = 4.0;
            inst.uv[1] = f32::from(u16::from(inset_ok) | (mask << 1));
            instances.push(*inst);
        }
    };

    let can_fuse_miter = matches!(join, kurbo::Join::Miter);
    let mut emitted_start_cap = !start_round || range.start != 0;
    let mut emitted_end_cap = !end_round || range.end != num_segs;
    let first_seg = segs[0];
    let mut prev_seg = if range.start > 0 {
        Some(segs[range.start - 1])
    } else if closed {
        Some(segs[num_segs - 1])
    } else {
        None
    };
    let mut cur_seg = segs[range.start];
    let mut next_seg = if range.start + 1 < num_segs {
        Some(segs[range.start + 1])
    } else if closed {
        Some(segs[0])
    } else {
        None
    };
    let mut start_join = prev_seg.map(|p| {
        classify_polyline_join(
            p,
            !closed && range.start == 1,
            cur_seg,
            !closed && range.start + 1 == num_segs,
            dev_hw,
            can_fuse_miter,
            ml2,
        )
    });
    let mut work_inst = *template;

    let range_end = range.end;
    for k in range {
        let is_open_start = !closed && k == 0;
        let is_open_end = !closed && k + 1 == num_segs;
        let cur_offscreen = seg_outside(cur_seg);
        if let (Some(prev), Some(sj)) = (prev_seg, start_join)
            && (!cur_offscreen || !seg_outside(prev))
        {
            emit_join(
                instances,
                &mut work_inst,
                &mut has_opaque_polygon,
                prev,
                !closed && k == 1,
                cur_seg,
                is_open_end,
                sj,
            );
        }
        let end_join = next_seg.map(|nx| {
            classify_polyline_join(
                cur_seg,
                is_open_start,
                nx,
                !closed && k + 2 == num_segs,
                dev_hw,
                can_fuse_miter,
                ml2,
            )
        });

        if !cur_offscreen {
            // Fast path: interior segment whose both joins fused into
            // adjacent trapezoids (`FusedMiter -> FusedMiter`), with no
            // round caps and no opaque-interior inset check.
            if !(check_seg_inset || start_round && k == 0 || end_round && k + 1 == num_segs)
                && let (
                    Some(PolylineJoin::FusedMiter {
                        left_turn: s_left,
                        d_in: s_din,
                        inner: s_inner,
                        miter: s_miter,
                    }),
                    Some(PolylineJoin::FusedMiter {
                        left_turn: e_left,
                        d_in: e_din,
                        inner: e_inner,
                        miter: e_miter,
                    }),
                ) = (start_join, end_join)
            {
                let (v0, v3, v0_u, u_lo) = if s_left {
                    (s_miter, s_inner, -s_din, 0.0_f64)
                } else {
                    (s_inner, s_miter, s_din, -2.0 * s_din)
                };
                let (v1, v2, v1_u) = if e_left {
                    (e_miter, e_inner, cur_seg.len + e_din)
                } else {
                    (e_inner, e_miter, cur_seg.len - e_din)
                };
                if v1_u - v0_u > 1e-6 {
                    let u_hi = cur_seg.len + e_din - v0_u;
                    work_inst.bounds = [
                        f32_f64(u_lo - 1.5),
                        -1.5,
                        f32_f64(u_hi + 1.5),
                        f32_f64(2.0_f64.mul_add(dev_hw, 1.5)),
                    ];
                    work_inst.uv[0] = 4.0;
                    // hard_mask = (1 << 3) | (1 << 1) = 10 -> (10 << 1) | 512 = 532.
                    work_inst.uv[1] = 532.0;
                    pack_device_quad(&mut work_inst, &[v0, v1, v2, v3]);
                    instances.push(work_inst);
                }
            } else {
                let mut u_minus_lo = if is_open_start && matches!(start_cap, kurbo::Cap::Square) {
                    -dev_hw
                } else {
                    0.0
                };
                let mut u_plus_lo = u_minus_lo;
                let mut u_minus_hi = cur_seg.len
                    + if is_open_end && matches!(end_cap, kurbo::Cap::Square) {
                        dev_hw
                    } else {
                        0.0
                    };
                let mut u_plus_hi = u_minus_hi;
                let mut hard_mask = 0_u8;
                if is_open_start && matches!(start_cap, kurbo::Cap::Round) {
                    hard_mask |= 1 << 3;
                }
                if is_open_end && matches!(end_cap, kurbo::Cap::Round) {
                    hard_mask |= 1 << 1;
                }
                let mut start_bisected = false;
                let mut end_bisected = false;
                match start_join {
                    Some(PolylineJoin::Collinear | PolylineJoin::FusedMiter { .. }) => {
                        hard_mask |= 1 << 3;
                    }
                    Some(PolylineJoin::Retract {
                        left_turn, d_in, ..
                    }) => {
                        hard_mask |= 1 << 3;
                        if left_turn {
                            u_plus_lo += d_in;
                        } else {
                            u_minus_lo += d_in;
                        }
                    }
                    Some(PolylineJoin::Bisect { u_cut, .. }) => {
                        hard_mask |= 1 << 3;
                        u_minus_lo = u_cut;
                        u_plus_lo = u_cut;
                        start_bisected = true;
                    }
                    None => {}
                }
                match end_join {
                    Some(PolylineJoin::Collinear | PolylineJoin::FusedMiter { .. }) => {
                        hard_mask |= 1 << 1;
                    }
                    Some(PolylineJoin::Retract {
                        left_turn, d_in, ..
                    }) => {
                        hard_mask |= 1 << 1;
                        if left_turn {
                            u_plus_hi -= d_in;
                        } else {
                            u_minus_hi -= d_in;
                        }
                    }
                    Some(PolylineJoin::Bisect { u_cut, .. }) => {
                        hard_mask |= 1 << 1;
                        u_minus_hi = cur_seg.len - u_cut;
                        u_plus_hi = cur_seg.len - u_cut;
                        end_bisected = true;
                    }
                    None => {}
                }

                let n_left = Vec2::new(-cur_seg.t.y, cur_seg.t.x);
                let mut verts = [
                    cur_seg.a + cur_seg.t * u_minus_lo - n_left * dev_hw,
                    cur_seg.a + cur_seg.t * u_minus_hi - n_left * dev_hw,
                    cur_seg.a + cur_seg.t * u_plus_hi + n_left * dev_hw,
                    cur_seg.a + cur_seg.t * u_plus_lo + n_left * dev_hw,
                ];
                match start_join {
                    Some(PolylineJoin::Collinear) => {
                        if let Some(prev) = prev_seg {
                            let pn = Vec2::new(-prev.t.y, prev.t.x);
                            verts[0] = prev.a + prev.t * prev.len - pn * dev_hw;
                            verts[3] = prev.a + prev.t * prev.len + pn * dev_hw;
                        }
                    }
                    Some(PolylineJoin::FusedMiter {
                        left_turn,
                        inner,
                        miter,
                        ..
                    }) => {
                        if left_turn {
                            verts[0] = miter;
                            verts[3] = inner;
                        } else {
                            verts[0] = inner;
                            verts[3] = miter;
                        }
                    }
                    Some(PolylineJoin::Retract {
                        left_turn, inner, ..
                    }) => {
                        if left_turn {
                            verts[3] = inner;
                        } else {
                            verts[0] = inner;
                        }
                    }
                    _ => {}
                }
                match end_join {
                    Some(PolylineJoin::FusedMiter {
                        left_turn,
                        inner,
                        miter,
                        ..
                    }) => {
                        if left_turn {
                            verts[1] = miter;
                            verts[2] = inner;
                        } else {
                            verts[1] = inner;
                            verts[2] = miter;
                        }
                    }
                    Some(PolylineJoin::Retract {
                        left_turn, inner, ..
                    }) => {
                        if left_turn {
                            verts[2] = inner;
                        } else {
                            verts[1] = inner;
                        }
                    }
                    _ => {}
                }

                let edge = verts[1] - verts[0];
                let len = edge.dot(cur_seg.t);
                if len > 1e-6 {
                    let mut u_lo = 0.0_f64.min((verts[3] - verts[0]).dot(cur_seg.t));
                    let mut u_hi = len.max((verts[2] - verts[0]).dot(cur_seg.t));
                    let v_lo = 0.0_f64;
                    let v_hi = 2.0 * dev_hw;
                    let has_start_cap = start_round && k == 0 && !start_bisected;
                    let has_end_cap = end_round && k + 1 == num_segs && !end_bisected;
                    if has_start_cap {
                        emitted_start_cap = true;
                        u_lo -= dev_hw;
                    }
                    if has_end_cap {
                        emitted_end_cap = true;
                        u_hi += dev_hw;
                    }
                    let has_retract = matches!(start_join, Some(PolylineJoin::Retract { .. }))
                        || matches!(end_join, Some(PolylineJoin::Retract { .. }));
                    let is_rect = !has_retract
                        && !matches!(start_join, Some(PolylineJoin::FusedMiter { .. }))
                        && !matches!(end_join, Some(PolylineJoin::FusedMiter { .. }));
                    let h_edge = f64::midpoint(cur_seg.t.x.abs(), cur_seg.t.y.abs()) + 0.01;
                    let inset_ok = if !check_seg_inset || len <= 1.5 || dev_hw <= h_edge {
                        false
                    } else if is_rect {
                        len > 2.0 * h_edge
                    } else if !has_retract {
                        // FusedMiter tilts each end seam by at most 45° (cos >= 0.0),
                        // so the AA inset pulls each end inward by at most ~1.5 px.
                        let len_top = (verts[2] - verts[3]).dot(cur_seg.t);
                        len > 3.2 && len_top > 3.2
                    } else {
                        let len_top = (verts[2] - verts[3]).dot(cur_seg.t);
                        len > 4.0 && len_top > 4.0 && convex_hull_flags(&verts, true).0
                    };
                    let flags: u16 = u16::from(inset_ok)
                        | (u16::from(hard_mask) << 1)
                        | 512
                        | if has_start_cap { 2048 } else { 0 }
                        | if has_end_cap { 4096 } else { 0 };
                    work_inst.bounds = [
                        f32_f64(u_lo - 1.5),
                        f32_f64(v_lo - 1.5),
                        f32_f64(u_hi + 1.5),
                        f32_f64(v_hi + 1.5),
                    ];
                    work_inst.uv[0] = 4.0;
                    work_inst.uv[1] = f32::from(flags);
                    if has_start_cap || has_end_cap {
                        pack_device_vertices(
                            &mut work_inst,
                            &[
                                verts[0],
                                verts[1],
                                verts[2],
                                verts[3],
                                if has_start_cap {
                                    first_seg.a
                                } else {
                                    Point::ZERO
                                },
                                Point::new(dev_hw, 0.0),
                                if has_end_cap { cur_seg.b } else { Point::ZERO },
                            ],
                        );
                        instances.push(work_inst);
                        work_inst.inner = template.inner;
                    } else {
                        pack_device_quad(&mut work_inst, &verts);
                        instances.push(work_inst);
                    }
                }
            }
        }

        if k + 1 < range_end {
            prev_seg = Some(cur_seg);
            cur_seg = segs[k + 1];
            next_seg = if k + 2 < num_segs {
                Some(segs[k + 2])
            } else if closed {
                Some(segs[0])
            } else {
                None
            };
            start_join = end_join;
        }
    }

    if !emitted_start_cap && !seg_outside(first_seg) {
        let c = first_seg.a;
        let t = first_seg.t;
        let n_left = Vec2::new(-t.y, t.x);
        let pad = dev_hw + 1.5;
        pack_device_quad(
            &mut work_inst,
            &[
                c,
                Point::new(dev_hw, 0.0),
                c - n_left * dev_hw,
                c + n_left * dev_hw,
            ],
        );
        work_inst.bounds = [
            f32_f64((c.x - pad).floor()),
            f32_f64((c.y - pad).floor()),
            f32_f64((c.x + pad).ceil()),
            f32_f64((c.y + pad).ceil()),
        ];
        work_inst.uv[0] = 1.0;
        work_inst.uv[1] = 0.0;
        instances.push(work_inst);
    }
    let last_seg = segs[num_segs - 1];
    if !emitted_end_cap && !seg_outside(last_seg) {
        let c = last_seg.b;
        let t = last_seg.t;
        let n_left = Vec2::new(-t.y, t.x);
        let pad = dev_hw + 1.5;
        pack_device_quad(
            &mut work_inst,
            &[
                c,
                Point::new(dev_hw, 0.0),
                c + n_left * dev_hw,
                c - n_left * dev_hw,
            ],
        );
        work_inst.bounds = [
            f32_f64((c.x - pad).floor()),
            f32_f64((c.y - pad).floor()),
            f32_f64((c.x + pad).ceil()),
            f32_f64((c.y + pad).ceil()),
        ];
        work_inst.uv[0] = 1.0;
        work_inst.uv[1] = 0.0;
        instances.push(work_inst);
    }
    has_opaque_polygon
}

impl Lowering<'_> {
    /// Emits an analytic stroked polyline (`KIND_POLYLINE`) with `2..=8`
    /// vertices under an isotropic transform, bypassing `kurbo::stroke`
    /// expansion, planar winding resolution, and CPU atlas rasterization.
    /// Falls back to the general stroke path on anisotropic/sheared transforms,
    /// shader paints, or forced non-automatic coverage routes.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the unpacked Op::Polyline fields"
    )]
    fn emit_polyline(
        &mut self,
        local: Affine,
        vertices: &[Point; 8],
        count: u8,
        closed: bool,
        hw: f64,
        miter_limit: f64,
        start_cap: kurbo::Cap,
        end_cap: kurbo::Cap,
        join: kurbo::Join,
        paint: &ResolvedPaint,
        glyphs: &GlyphContext<'_>,
        geometry: &mut GeometryCache,
    ) -> Result<Option<NonZeroU64>, RenderError> {
        if self.try_emit_polyline_analytic(
            local,
            vertices,
            count,
            closed,
            hw,
            miter_limit,
            start_cap,
            end_cap,
            join,
            paint,
        ) {
            return Ok(None);
        }
        let n = usize::from(count);
        let raster = self.transform * local;
        // Cold fallback: reconstruct ShapeData::Path + Stroke and route through
        // the general stroke pipeline.
        self.transform = raster;
        let mut elements = Vec::with_capacity(n + usize::from(closed));
        elements.push(PathEl::MoveTo(vertices[0]));
        for &p in &vertices[1..n] {
            elements.push(PathEl::LineTo(p));
        }
        if closed {
            elements.push(PathEl::ClosePath);
        }
        let shape = ShapeData::Path {
            elements: elements.into(),
            rule: FillRule::NonZero,
        };
        let stroke = kurbo::Stroke::new(hw * 2.0)
            .with_join(join)
            .with_miter_limit(miter_limit)
            .with_start_cap(start_cap)
            .with_end_cap(end_cap);
        let tolerance = path::FLATTEN / self.transform.spectral_norm().max(1e-12);
        if self.compute.is_some()
            && self.coverage_route == path::CoverageRoute::Gpu
            && !matches!(paint, ResolvedPaint::Shader(_))
        {
            return self
                .stroke_gpu(FillRule::NonZero, &shape, &stroke, paint, tolerance)
                .map(|()| None);
        }
        let outline = OutlineRef::Stroke {
            shape: &shape,
            stroke: &stroke,
        };
        self.path(
            outline.content(tolerance),
            FillRule::NonZero,
            (|| outline.build(tolerance), || outline.bounds()),
            paint,
            glyphs,
            geometry,
        )
    }

    /// Pure analytic emission of a `2..=8`-vertex stroked polyline with no
    /// atlas or geometry cache access. Returns `true` when emitted or culled.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "mirrors the unpacked Op::Polyline fields and tight miter-aware bbox computation"
    )]
    fn try_emit_polyline_analytic(
        &mut self,
        local: Affine,
        vertices: &[Point; 8],
        count: u8,
        closed: bool,
        hw: f64,
        miter_limit: f64,
        start_cap: kurbo::Cap,
        end_cap: kurbo::Cap,
        join: kurbo::Join,
        paint: &ResolvedPaint,
    ) -> bool {
        let n = usize::from(count);
        let raster = self.transform * local;
        let iso = isotropic_scale(raster);
        let fallback = self.coverage_route != path::CoverageRoute::Automatic
            || matches!(paint, ResolvedPaint::Shader(_))
            || iso.is_none();
        if !fallback && let Some(scale) = iso {
            let dev_hw = hw * scale;
            if dev_hw.is_finite() && dev_hw > 0.0 {
                let mut dev = [Point::ZERO; 8];
                let mut valid = true;
                let mut min_x = f64::INFINITY;
                let mut min_y = f64::INFINITY;
                let mut max_x = f64::NEG_INFINITY;
                let mut max_y = f64::NEG_INFINITY;
                for (dst, &src) in dev[..n].iter_mut().zip(&vertices[..n]) {
                    let p = raster * src;
                    if !p.x.is_finite() || !p.y.is_finite() {
                        valid = false;
                        break;
                    }
                    *dst = p;
                    min_x = min_x.min(p.x);
                    min_y = min_y.min(p.y);
                    max_x = max_x.max(p.x);
                    max_y = max_y.max(p.y);
                }
                let cull_pad = dev_hw
                    * if matches!(join, kurbo::Join::Miter) {
                        miter_limit.max(std::f64::consts::SQRT_2)
                    } else if !closed
                        && (matches!(start_cap, kurbo::Cap::Square)
                            || matches!(end_cap, kurbo::Cap::Square))
                    {
                        std::f64::consts::SQRT_2
                    } else {
                        1.0
                    };
                let x0 = (min_x - cull_pad - 1.5).floor();
                let y0 = (min_y - cull_pad - 1.5).floor();
                let x1 = (max_x + cull_pad + 1.5).ceil();
                let y1 = (max_y + cull_pad + 1.5).ceil();
                if valid
                    && self.is_surface_pass()
                    && Rect::new(x0, y0, x1, y1)
                        .intersect(self.visible_rect())
                        .is_zero_area()
                {
                    return true;
                }
                let num_segs = if closed { n } else { n - 1 };
                let mut tangents = [Vec2::ZERO; 8];
                let mut seg_lens = [0.0_f64; 8];
                if valid {
                    for i in 0..num_segs {
                        let next = if i + 1 == n { 0 } else { i + 1 };
                        let ab = dev[next] - dev[i];
                        let len2 = ab.hypot2();
                        if !len2.is_finite() || len2 <= 1e-8 {
                            valid = false;
                            break;
                        }
                        let len = len2.sqrt();
                        seg_lens[i] = len;
                        let inv_len = len.recip();
                        tangents[i] = Vec2::new(ab.x * inv_len, ab.y * inv_len);
                    }
                }
                if valid {
                    if self.clip.is_none() {
                        self.command_bounds = [f32_f64(x0), f32_f64(y0), f32_f64(x1), f32_f64(y1)];
                    }
                    let paint_data = self.resolved_paint(paint);
                    let opaque_src_over = paint_data.kind == PAINT_SOLID
                        && (paint_data.color[3] - 1.0).abs() == 0.0
                        && self
                            .frame
                            .open
                            .as_ref()
                            .is_some_and(|o| o.pipeline == PipelineKind::SrcOver);
                    if opaque_src_over {
                        let mut convex_tpl = self.base(KIND_CONVEX, affine(raster), self.clip);
                        self.apply_paint(&mut convex_tpl, &paint_data);
                        if self.emit_opaque_convex_polyline(
                            &dev,
                            n,
                            closed,
                            &tangents,
                            &seg_lens,
                            dev_hw,
                            miter_limit,
                            start_cap,
                            end_cap,
                            join,
                            &convex_tpl,
                        ) {
                            return true;
                        }
                    }
                    let mut join_radii = [dev_hw; 8];
                    if matches!(join, kurbo::Join::Miter) {
                        let ml2 = miter_limit * miter_limit;
                        let first_j = usize::from(!closed);
                        let end_j = if closed { n } else { n - 1 };
                        for j in first_j..end_j {
                            let prev = if j == 0 { num_segs - 1 } else { j - 1 };
                            let t0 = tangents[prev];
                            let t1 = tangents[j];
                            let cross = t0.cross(t1);
                            let cos_a = t0.dot(t1);
                            if cross.abs() > 1e-5
                                && 1.0 + cos_a > 1e-6
                                && 2.0 <= ml2 * (1.0 + cos_a)
                            {
                                join_radii[prev] = dev_hw * (2.0 / (1.0 + cos_a)).sqrt();
                            }
                        }
                    }
                    let mut inst = self.base(KIND_POLYLINE, affine(raster), self.clip);
                    pack_device_vertices(&mut inst, &dev[..n]);
                    inst.params[0] = f32_f64(dev_hw);
                    inst.uv[0] = f32_f64(miter_limit);
                    let base_flags: u32 = u32::from(count)
                        | (cap_code(start_cap) << 4)
                        | (cap_code(end_cap) << 6)
                        | (join_code(join) << 8)
                        | (u32::from(closed) << 10);
                    self.apply_paint(&mut inst, &paint_data);
                    self.set_variant(&inst);
                    self.record_instance_kind(&inst);
                    let first = self.frame.instances.len();
                    check_instance_bound(first + num_segs);
                    self.frame.instances.reserve(num_segs);
                    let base_margin = dev_hw + 1.5;
                    let join_clear = |t_adj: Vec2, t_self: Vec2, jr: f64, l_adj: f64| -> f64 {
                        let cos_a = t_adj.dot(t_self);
                        if cos_a >= 0.0 {
                            return jr + 0.85;
                        }
                        let sin_a = t_adj.cross(t_self).abs();
                        if sin_a < 1e-4 {
                            return l_adj + dev_hw + 1.0;
                        }
                        let u_sep = (dev_hw + 0.85) * (1.0 - cos_a) / sin_a;
                        let u_end = l_adj.mul_add(-cos_a, dev_hw) + 0.85;
                        (jr + 0.85).max(u_sep.min(u_end))
                    };
                    for k in 0..num_segs {
                        let lo_ext = if !closed && k == 0 && matches!(start_cap, kurbo::Cap::Square)
                        {
                            dev_hw
                        } else {
                            0.0
                        };
                        let hi_ext = if !closed
                            && k + 1 == num_segs
                            && matches!(end_cap, kurbo::Cap::Square)
                        {
                            dev_hw
                        } else {
                            0.0
                        };
                        let lo_u = -(lo_ext + base_margin);
                        let mut hi_u = seg_lens[k] + hi_ext + base_margin;
                        if matches!(join, kurbo::Join::Miter) && (closed || k + 1 < num_segs) {
                            // A miter tip lies on this segment's outer offset line
                            // (`|perp| == dev_hw`), so it extends only axially past
                            // `seg_lens[k]` by `sqrt(r² - hw²)` and never widens `side`.
                            let jr = join_radii[k];
                            let miter_u = jr.mul_add(jr, -(dev_hw * dev_hw)).max(0.0).sqrt();
                            hi_u = hi_u.max(seg_lens[k] + miter_u + 1.5);
                        }
                        inst.bounds = [
                            f32_f64(lo_u),
                            f32_f64(-base_margin),
                            f32_f64(hi_u),
                            f32_f64(base_margin),
                        ];
                        let mut fast_bits = 0_u32;
                        let mut safe_lo = if !closed && k == 0 {
                            if matches!(start_cap, kurbo::Cap::Butt) {
                                0.85
                            } else {
                                dev_hw + 0.85
                            }
                        } else {
                            let prev = if k == 0 { num_segs - 1 } else { k - 1 };
                            join_clear(
                                tangents[prev],
                                tangents[k],
                                join_radii[prev],
                                seg_lens[prev],
                            )
                        };
                        let mut safe_hi = seg_lens[k]
                            - if !closed && k + 1 == num_segs {
                                if matches!(end_cap, kurbo::Cap::Butt) {
                                    0.85
                                } else {
                                    dev_hw + 0.85
                                }
                            } else {
                                let next = if k + 1 == num_segs { 0 } else { k + 1 };
                                join_clear(
                                    tangents[next],
                                    tangents[k],
                                    join_radii[k],
                                    seg_lens[next],
                                )
                            };
                        if safe_lo < safe_hi && num_segs >= 3 {
                            let prev = if k == 0 {
                                if closed { num_segs - 1 } else { usize::MAX }
                            } else {
                                k - 1
                            };
                            let next = if k + 1 == num_segs {
                                if closed { 0 } else { usize::MAX }
                            } else {
                                k + 1
                            };
                            let tk = tangents[k];
                            let nk = Vec2::new(-tk.y, tk.x);
                            let ak = dev[k];
                            let pad_v = dev_hw.mul_add(2.0, 2.0);
                            for m in 0..num_segs {
                                if m == k || m == prev || m == next {
                                    continue;
                                }
                                let m_next = if m + 1 == n { 0 } else { m + 1 };
                                let p0 = dev[m] - ak;
                                let p1 = dev[m_next] - ak;
                                let v0 = p0.dot(nk);
                                let v1 = p1.dot(nk);
                                if v0.max(v1) < -pad_v || v0.min(v1) > pad_v {
                                    continue;
                                }
                                let u0 = p0.dot(tk);
                                let u1 = p1.dot(tk);
                                let u_min = u0.min(u1) - pad_v;
                                let u_max = u0.max(u1) + pad_v;
                                if u_max <= safe_lo || u_min >= safe_hi {
                                    continue;
                                }
                                if u_min <= safe_lo && u_max < safe_hi {
                                    safe_lo = u_max;
                                } else if u_max >= safe_hi && u_min > safe_lo {
                                    safe_hi = u_min;
                                } else {
                                    safe_lo = seg_lens[k] + 1.0;
                                    break;
                                }
                            }
                        }
                        let pad_lo = safe_lo;
                        let pad_hi = seg_lens[k] - safe_hi;
                        let lo_step = (pad_lo * 0.5).ceil();
                        let hi_step = (pad_hi * 0.5).ceil();
                        if lo_step.is_finite()
                            && hi_step.is_finite()
                            && lo_step <= 15.0
                            && hi_step <= 15.0
                            && (lo_step + hi_step) * 2.0 < seg_lens[k]
                        {
                            #[expect(
                                clippy::cast_possible_truncation,
                                clippy::cast_sign_loss,
                                reason = "4-bit step values are finite in [1.0, 15.0]"
                            )]
                            {
                                let lo4 = (lo_step.max(1.0) as u32).min(15);
                                let hi4 = (hi_step.max(1.0) as u32).min(15);
                                fast_bits = 32768 | (lo4 << 16) | (hi4 << 20);
                            }
                        }
                        #[expect(
                            clippy::cast_precision_loss,
                            clippy::cast_possible_truncation,
                            reason = "24-bit integer fits losslessly in f32 mantissa"
                        )]
                        {
                            inst.uv[1] =
                                (base_flags | 2048 | fast_bits | ((k as u32) << 12)) as f32;
                        }
                        self.frame.instances.push(inst);
                    }
                    if let Some(pending) = self.mask_pending {
                        self.mask_patches.extend(
                            (first..self.frame.instances.len())
                                .map(|i| (instance_index(i), pending)),
                        );
                    }
                    return true;
                }
            }
        }
        false
    }

    /// The forced GPU route of a stroke: the compute stroker consumes the
    /// centerline under the full transform (water-rs/waterui#2544).
    #[cold]
    #[inline(never)]
    fn stroke_gpu(
        &mut self,
        rule: FillRule,
        shape: &ShapeData,
        stroke: &kurbo::Stroke,
        paint: &ResolvedPaint,
        tolerance: f64,
    ) -> Result<(), RenderError> {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "surface sizes fit u32"
        )]
        let surface = (self.width as u32, self.height as u32);
        let prepared = path::stroke::prepare(
            shape,
            stroke,
            self.transform,
            tolerance,
            (f64::from(surface.0), f64::from(surface.1)),
        )?;
        let content = path::hash_stroke_identity(shape, stroke);
        self.emit_gpu_path(rule, content, prepared, paint, None, surface);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn bitmap_glyph(
        &mut self,
        local: Affine,
        font_id: u64,
        glyph_id: u32,
        size: f32,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let font = glyphs
            .fonts
            .get(&font_id)
            .ok_or_else(|| RenderError::Font(format!("unregistered font {font_id}")))?;
        let bitmap_font = font
            .bitmap
            .as_ref()
            .ok_or_else(|| RenderError::Font("bitmap glyph has no bitmap font".into()))?;
        let transform = self.transform * local;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "bitmap strike metadata uses f32 ppem"
        )]
        let device_ppem = (f64::from(size) * transform.spectral_norm()) as f32;
        let strike = bitmap_font.select(device_ppem);
        let key = super::bitmap::BitmapKey {
            font: font_id,
            strike,
            glyph: glyph_id,
        };
        let (em, width, height, sampling_flags) = if let Some(bitmap) = glyphs.bitmaps.get(&key) {
            let image = &bitmap.image;
            (bitmap.em, image.width, image.height, image.sampling_flags)
        } else if let Some(found) = self.pending.iter().find_map(|raster| {
            let PendingRaster::Bitmap {
                key: pending_key,
                em,
                width,
                height,
                upload,
            } = raster
            else {
                return None;
            };
            (*pending_key == key).then_some((*em, *width, *height, upload.flags))
        }) {
            found
        } else {
            let Some(decoded) =
                super::bitmap::decode(&font.data, font.index, bitmap_font, strike, glyph_id)?
            else {
                return Ok(());
            };
            let em = decoded.em;
            let (width, height) = (decoded.width, decoded.height);
            let upload = super::image_storage::Upload::rgba8(
                decoded.rgba,
                cherenkov::ImageColorSpace::Srgb,
                decoded.premultiplied,
            );
            let sampling_flags = upload.flags;
            self.pending.push(PendingRaster::Bitmap {
                key,
                em,
                width,
                height,
                upload,
            });
            self.glyphs += 1;
            (em, width, height, sampling_flags)
        };
        // The glyph realizes as `Command::Image` of its bitmap over the
        // placed em box would: the same fill, placement and image paint.
        let size = f64::from(size);
        let rect = Rect::new(size * em.x0, size * em.y0, size * em.x1, size * em.y1);
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return Ok(());
        }
        let Some(boxed) = box_shape(&ShapeData::Rect(rect))? else {
            return Ok(());
        };
        let paint = super::prepared::image_paint(
            boxed.extra.inverse(),
            super::prepared::image_placement(&rect, width, height),
            (width, height),
            (cherenkov::Extend::Pad, cherenkov::Extend::Pad),
            cherenkov::Sampling::Linear,
            sampling_flags,
        );
        self.shaped(
            &ShapedGeometry {
                kind: KIND_FILL,
                local: local * boxed.extra,
                ambient: local,
                shape: boxed.shape,
                inner: None,
                bounds: boxed.bounds,
                extra_margin: 0.0,
                param_x: 0.0,
                flags: 0,
            },
            |this| {
                this.set_image(Some(ImageSource::Bitmap(key)));
                Ok(paint)
            },
        )
    }

    /// Emits one shaped instance whose paint `paint` resolves once the
    /// instance is known to cover anything.
    fn shaped(
        &mut self,
        geometry: &ShapedGeometry,
        paint: impl FnOnce(&mut Self) -> Result<PaintData, RenderError>,
    ) -> Result<(), RenderError> {
        let ShapedGeometry {
            kind,
            local,
            ambient,
            shape,
            inner,
            bounds,
            extra_margin,
            param_x,
            flags,
        } = *geometry;
        let margin = extra_margin + self.margin(self.transform * ambient);
        let b = bounds.inflate(margin, margin);
        if b.width() <= 0.0 || b.height() <= 0.0 {
            return Ok(());
        }
        let to_device = self.transform * local;
        let device_b = Self::device_bbox_fast(to_device, b);
        if self.is_surface_pass() && self.is_outside_visible(device_b) {
            return Ok(());
        }
        if self.clip.is_none() {
            self.command_bounds = [
                f32_f64(device_b.x0),
                f32_f64(device_b.y0),
                f32_f64(device_b.x1),
                f32_f64(device_b.y1),
            ];
        }
        let mut inst = self.base(kind, affine(to_device), self.clip);
        inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
        inst.shape = shape;
        if let Some(inner) = inner {
            inst.inner = inner;
        }
        inst.params[0] = param_x;
        let paint = paint(self)?;
        self.apply_paint(&mut inst, &paint);
        inst.meta[3] |= flags << 24;
        self.push_shaped(inst, to_device, bounds, margin);
        Ok(())
    }

    /// A following opaque box hides a rectangle inside each pair of its corner rows.
    #[inline]
    #[expect(
        clippy::float_cmp,
        reason = "occlusion requires exact opacity and matching axes"
    )]
    fn shadow_cover(&mut self, op: &Op, next: Option<&Op>) -> Option<Cover> {
        let Op::Shadow { local, .. } = op else {
            return None;
        };
        let Some(Op::Shaped {
            kind: KIND_FILL,
            local: fill,
            ambient,
            shape,
            bounds,
            paint,
            flags: 0,
            ..
        }) = next
        else {
            return None;
        };
        if !matches!(paint, ResolvedPaint::Solid(color) if color[3] == 1.0) {
            return None;
        }
        let relative = local.inverse() * *fill;
        let [scale_x, skew_y, skew_x, scale_y, offset_x, offset_y] = relative.as_coeffs();
        if [scale_x, skew_y, skew_x, scale_y] != [1.0, 0.0, 0.0, 1.0] {
            return None;
        }
        let max_r = f64::from(shape.radii.iter().copied().fold(0.0, f32::max));
        let m = self.margin(self.transform * *ambient) + 1.0;
        Some(Cover {
            wide: bounds.inset((-m, -(max_r + m))) + Vec2::new(offset_x, offset_y),
            tall: bounds.inset((-(max_r + m), -m)) + Vec2::new(offset_x, offset_y),
        })
    }

    /// Emit one `KIND_SPAN` interior rect and its 4 surrounding `KIND_FILL` border strips.
    fn push_span_and_border(
        &mut self,
        inst: &mut Instance,
        span: Rect,
        inner_local: Rect,
        outer_local: Rect,
    ) {
        inst.meta[0] = KIND_SPAN;
        inst.bounds = [
            f32_f64(span.x0),
            f32_f64(span.y0),
            f32_f64(span.x1),
            f32_f64(span.y1),
        ];
        self.push_instance(inst);
        inst.meta[0] = KIND_FILL;
        for strip in border_strips(outer_local, inner_local)
            .into_iter()
            .filter(|r| r.width() > 0.0 && r.height() > 0.0)
        {
            inst.bounds = [
                f32_f64(strip.x0),
                f32_f64(strip.y0),
                f32_f64(strip.x1),
                f32_f64(strip.y1),
            ];
            self.push_instance(inst);
        }
    }

    /// Split a large aligned fill into its full-coverage interior and antialiased border.
    fn push_shaped(&mut self, mut inst: Instance, to_device: Affine, bounds: Rect, margin: f64) {
        let [scale_x, skew_y, skew_x, scale_y, offset_x, offset_y] = to_device.as_coeffs();
        if inst.meta[0] != KIND_FILL
            || skew_y != 0.0
            || skew_x != 0.0
            || scale_x == 0.0
            || scale_y == 0.0
        {
            self.push_instance(&inst);
            return;
        }
        let radius = f64::from(inst.shape.radii.iter().copied().fold(0.0, f32::max));
        let inner = bounds.inset(-(radius + margin + 1.0));
        let device = device_rect(to_device, inner);
        let span = Rect::new(
            device.x0.ceil(),
            device.y0.ceil(),
            device.x1.floor(),
            device.y1.floor(),
        );
        if inner.width() <= 0.0
            || inner.height() <= 0.0
            || device.area() < 4096.0
            || span.width() <= 0.0
            || span.height() <= 0.0
        {
            self.push_instance(&inst);
            return;
        }
        let (x0, x1) = if scale_x >= 0.0 {
            (
                (span.x0 - offset_x) / scale_x,
                (span.x1 - offset_x) / scale_x,
            )
        } else {
            (
                (span.x1 - offset_x) / scale_x,
                (span.x0 - offset_x) / scale_x,
            )
        };
        let (y0, y1) = if scale_y >= 0.0 {
            (
                (span.y0 - offset_y) / scale_y,
                (span.y1 - offset_y) / scale_y,
            )
        } else {
            (
                (span.y1 - offset_y) / scale_y,
                (span.y0 - offset_y) / scale_y,
            )
        };
        self.push_span_and_border(
            &mut inst,
            span,
            Rect::new(x0, y0, x1, y1),
            bounds.inflate(margin, margin),
        );
    }

    #[inline(never)]
    #[expect(
        clippy::cast_precision_loss,
        reason = "shadow mask tile dimensions are <= 128 and fit f32 exactly"
    )]
    fn resolve_shadow_mask(
        &mut self,
        raw: [u32; 4],
        shape: Shape,
        sigma_f32: f32,
        glyphs: &GlyphContext<'_>,
    ) -> Option<CachedShadowMaskHit> {
        let hit = shadow_mask_key_and_flat(shape, sigma_f32).and_then(|(key, flat_half)| {
            let (w, h, texels_per_sigma) = glyph::shadow_mask_dims(key);
            if !glyphs.atlas.can_ever_fit(w, h) {
                return None;
            }
            let (uv, pending) = if let Some(entry) = glyphs.atlas.shadow_mask(&key) {
                ([f32::from(entry.x), f32::from(entry.y)], None)
            } else if let Some(&pending_idx) = self.anchor_scratch.pending_shadow_masks.get(&key) {
                ([0.0, 0.0], Some(pending_idx))
            } else {
                let (rw, rh, texels) = glyph::rasterize_shadow_mask(key);
                let pending_idx =
                    u32::try_from(self.pending.len()).expect("pending count fits u32");
                self.pending.push(glyph::PendingRaster::ShadowMask {
                    key,
                    w: rw,
                    h: rh,
                    texels,
                });
                self.anchor_scratch
                    .pending_shadow_masks
                    .insert(key, pending_idx);
                ([0.0, 0.0], Some(pending_idx))
            };
            Some(CachedShadowMaskHit {
                flat_half,
                scale: texels_per_sigma / sigma_f32,
                max_uv: [(w - 1) as f32, (h - 1) as f32],
                uv,
                pending,
            })
        });
        self.anchor_scratch.last_shadow_mask = Some((raw, hit));
        hit
    }

    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "shared shadow emitter for Op::Shadow and Command::Shadow"
    )]
    fn emit_shadow(
        &mut self,
        to_device: Affine,
        shape: Shape,
        b: Rect,
        sigma_eff: f64,
        color: [f32; 4],
        cover: Option<Cover>,
        glyphs: &GlyphContext<'_>,
        is_streaming: bool,
    ) {
        if self.clip.is_none() && self.frame.instances.is_direct() {
            let device_b = Self::device_bbox_fast(to_device, b);
            self.command_bounds = [
                f32_f64(device_b.x0),
                f32_f64(device_b.y0),
                f32_f64(device_b.x1),
                f32_f64(device_b.y1),
            ];
        }
        if sigma_eff < 0.25 {
            let mut inst = self.base(KIND_FILL, affine(to_device), self.clip);
            inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
            inst.shape = shape;
            inst.color = color;
            inst.meta[1] = PAINT_SOLID;
            self.push_instance(&inst);
            return;
        }
        let sigma_f32 = f32_f64(sigma_eff);
        let r0_bits = shape.radii[0].to_bits();
        if shape.aspect.to_bits() == 1.0_f32.to_bits()
            && shape.exponent.to_bits() == 2.0_f32.to_bits()
            && shape.radii[1].to_bits() == r0_bits
            && shape.radii[2].to_bits() == r0_bits
            && shape.radii[3].to_bits() == r0_bits
        {
            let raw = [
                shape.half[0].to_bits(),
                shape.half[1].to_bits(),
                r0_bits,
                sigma_f32.to_bits(),
            ];
            let cached = match self.anchor_scratch.last_shadow_mask {
                Some((prev_raw, hit)) if prev_raw == raw => hit,
                _ => self.resolve_shadow_mask(raw, shape, sigma_f32, glyphs),
            };
            if let Some(hit) = cached {
                if hit.pending.is_none() && (self.layer_volatile || is_streaming) {
                    self.has_volatile_glyphs = true;
                }
                let mut inst = self.base(KIND_SHADOW, affine(to_device), self.clip);
                inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
                inst.shape = Shape {
                    half: hit.flat_half,
                    aspect: hit.scale,
                    exponent: 0.0,
                    radii: [hit.max_uv[0], hit.max_uv[1], 0.0, 0.0],
                };
                inst.params[0] = 0.0;
                inst.color = color;
                inst.uv[0] = hit.uv[0];
                inst.uv[1] = hit.uv[1];
                inst.meta[1] = PAINT_SOLID;
                let first = self.frame.instances.len();
                self.push_shadow_quads(&mut inst, b, cover);
                if let Some(pending_idx) = hit.pending {
                    for idx in first..self.frame.instances.len() {
                        let patch = (instance_index(idx), pending_idx, 0);
                        self.emission_patches.push(patch);
                        self.cell_patches.push(patch);
                    }
                }
                return;
            }
        }
        let mut inst = self.base(KIND_SHADOW, affine(to_device), self.clip);
        inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
        inst.shape = shape;
        inst.params[0] = sigma_f32;
        inst.color = color;
        inst.meta[1] = PAINT_SOLID;
        self.push_shadow_quads(&mut inst, b, cover);
    }

    /// Pushes `inst` either as one quad or, when the shadow's local
    /// `covered` region hides its interior, as the up-to-eight strips of
    /// `b \ covered`. The interior behind an opaque card is opaque
    /// shadow: coverage there is already saturated, so skipping it
    /// changes no pixels — the strips' bounds only bound rasterization.
    /// An opacity below 1 disables the split: a translucent group would
    /// composite each strip separately.
    #[inline(always)]
    #[expect(
        clippy::float_cmp,
        clippy::inline_always,
        reason = "the split is exact only at full opacity; keep shadow emission inline in realize_leaf"
    )]
    fn push_shadow_quads(&mut self, inst: &mut Instance, b: Rect, covered: Option<Cover>) {
        let c = covered.filter(|_| inst.params[1] == 1.0);
        match c {
            None => {
                inst.bounds = [f32_f64(b.x0), f32_f64(b.y0), f32_f64(b.x1), f32_f64(b.y1)];
                self.push_instance(inst);
            }
            Some(c) => {
                for strip in cover_strips(b, c) {
                    inst.bounds = [
                        f32_f64(strip.x0),
                        f32_f64(strip.y0),
                        f32_f64(strip.x1),
                        f32_f64(strip.y1),
                    ];
                    self.push_instance(inst);
                }
            }
        }
    }

    /// Bounds-dependent shader preparation must not expand ordinary path replay.
    #[cold]
    #[inline(never)]
    fn shader_outline(
        &mut self,
        make: impl FnOnce() -> BezPath,
        paint: &super::prepared::ResolvedShader,
    ) -> Result<(BezPath, PaintData), RenderError> {
        let path = make();
        let data = self.shader_paint(paint, kurbo::Shape::bounding_box(&path), self.transform)?;
        Ok((path, data))
    }

    /// A path or stroked outline: rasterize once per
    /// (content, matrix, subpixel, surface) and replay spans plus atlas
    /// cells. `content` hashes the draw's semantics; `make` builds the
    /// local outline only on a geometry miss, so replays cost no `BezPath` or
    /// stroke work. Coverage clipped by the surface is stored under the
    /// offset-specific key: it is only valid at that integer offset.
    ///
    /// The geometry — flattened, winding-resolved segments in a
    /// translation-normalized frame — is retained per content in
    /// `geometry`: a new placement pays only the coverage integration,
    /// and a coverage hit costs only the replay.
    /// Returns the geometry's digest for the emission to carry, `None`
    /// on the GPU coverage route.
    fn path(
        &mut self,
        content: u64,
        rule: FillRule,
        (make, bounds): (impl FnOnce() -> BezPath, impl FnOnce() -> Rect),
        paint: &ResolvedPaint,
        glyphs: &GlyphContext<'_>,
        geometry: &mut GeometryCache,
    ) -> Result<Option<NonZeroU64>, RenderError> {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "surface sizes fit u32"
        )]
        let surface = (self.width as u32, self.height as u32);
        let pl = path::placement(content, self.transform, surface);
        let mut make = Some(make);
        let (shader_path, shader_data) = if let ResolvedPaint::Shader(shader) = paint {
            let (path, data) = self.shader_outline(make.take().expect("path factory"), shader)?;
            (Some(path), Some(data))
        } else {
            (None, None)
        };
        // Scope item 7: the GPU route needs the device's compute
        // capability; without it the CPU sweep runs even under the
        // #2546 force hook. The forced route cannot serve its emission
        // from the CPU atlas, so it decides before the hit checks.
        if self.compute.is_some() && self.coverage_route == path::CoverageRoute::Gpu {
            self.path_gpu(
                rule,
                &shader_path.unwrap_or_else(|| make.take().expect("path factory")()),
                paint,
                shader_data.as_ref(),
                surface,
                content,
            );
            return Ok(None);
        }
        let hit = glyphs
            .atlas
            .path(pl.key)
            .or_else(|| glyphs.atlas.path(pl.key_exact()));
        if let Some(emit) = hit {
            // A hit needs no `GeometryKey`: the stored digest the
            // miss recorded marks ownership the same way.
            self.replay(emit, None, pl.offset, paint, shader_data.as_ref());
            return Ok(emit.geometry);
        }
        if let Some(&pending) = self
            .pending_paths
            .get(&pl.key)
            .or_else(|| self.pending_paths.get(&pl.key_exact()))
        {
            let PendingRaster::Path { emit, .. } = &self.pending[pending as usize] else {
                unreachable!("pending path identity addresses a path");
            };
            let emit = emit.clone();
            self.replay(&emit, Some(pending), pl.offset, paint, shader_data.as_ref());
            return Ok(emit.geometry);
        }
        let [.., e, f] = pl.raster.as_coeffs();
        let (stored, pending) = 'stored: {
            let key = GeometryKey::new(content, rule, pl.raster);
            let digest = key.digest();
            let entry = geometry.entry(digest, key, || {
                if !self.path_visible(bounds(), self.transform) {
                    return None;
                }
                #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
                {
                    self.run_misses |= 1;
                }
                let local = shader_path.unwrap_or_else(|| make.take().expect("path factory")());
                Some(RetainedGeometry::new(local, pl.raster, rule))
            });
            let Some(entry) = entry else {
                return Ok(None);
            };
            let (to_device, device_bbox) = entry.placed(Vec2::new(e, f));
            let Some(grid @ (x0, y0, ..)) =
                path::grid(device_bbox, (f64::from(self.width), f64::from(self.height)))
            else {
                // Missing the surface at this offset says nothing about
                // other offsets — and an empty emission carries no bands,
                // so it could never be pinned or replayed later either.
                // Store nothing: an exact-key insert would never hit again
                // and could not be evicted for want of a slot (#119). The
                // flattened geometry stays retained for other placements.
                break 'stored (
                    PathEmit {
                        geometry: Some(digest),
                        ..PathEmit::default()
                    },
                    None,
                );
            };
            entry.state.resolve();
            let (segments, resolved_rule) = entry.state.segments();
            self.paths += 1;
            let (emit, cells, clipped) = path::emit_resolved(
                segments,
                to_device - Vec2::new(x0, y0),
                grid,
                resolved_rule,
                self.raster_scratch,
                &mut self.path_arena,
            )?;
            // Emission rects are relative to the placement offset; the
            // stored record keeps that frame and the digest hits return.
            let mut stored = emit.translated(-pl.offset.x, -pl.offset.y);
            stored.geometry = Some(digest);
            let key = if clipped { pl.key_exact() } else { pl.key };
            let pending = u32::try_from(self.pending.len()).expect("pending count fits u32");
            self.pending.push(PendingRaster::Path {
                key,
                emit: stored.clone(),
                cells,
            });
            self.pending_paths.insert(key, pending);
            (stored, Some(pending))
        };
        self.replay(&stored, pending, pl.offset, paint, shader_data.as_ref());
        Ok(stored.geometry)
    }

    /// Replays a cached path emission: `KIND_SPAN` runs and `KIND_GLYPH`
    /// cells at `offset` from their stored rects, painted like glyphs.
    fn replay(
        &mut self,
        emit: &PathEmit,
        pending: Option<u32>,
        offset: Vec2,
        paint: &ResolvedPaint,
        shader_data: Option<&PaintData>,
    ) {
        let paint = shader_data
            .copied()
            .unwrap_or_else(|| self.resolved_paint(paint));
        let mut template = self.base(KIND_SPAN, affine(self.transform), self.clip);
        self.apply_paint(&mut template, &paint);
        self.replay_quads(
            &template,
            emit.spans.iter().map(|rect| (*rect, [0.0; 2], 0)),
            offset,
        );
        template.meta[0] = KIND_GLYPH;
        let first = self.frame.instances.len();
        self.replay_quads(
            &template,
            emit.cells.iter().map(|cell| {
                (
                    cell.rect,
                    [f32::from(cell.x), f32::from(cell.y)],
                    cell.interior,
                )
            }),
            offset,
        );
        if let Some(pending) = pending {
            // Extending from the exact-size range grows each list at most
            // once per path, where a push per cell can grow it several times.
            let patches = (0..emit.cells.len()).map(|i| {
                (
                    u32::try_from(first + i).expect("instance index fits u32"),
                    pending,
                    u32::try_from(i).expect("cell index fits u32"),
                )
            });
            self.emission_patches.extend(patches.clone());
            self.cell_patches.extend(patches);
        }
    }

    /// The GPU coverage route of issue #2543: the path's curve elements
    /// go into a pending compute record untouched by the CPU — the
    /// coverage kernels flatten, bin and classify them on device and
    /// write compact geometry records into the path's coverage-arena
    /// block, which the draw's anchor joins in the vertex stage
    /// (water-rs/waterui#3081).
    fn path_gpu(
        &mut self,
        rule: FillRule,
        local: &BezPath,
        paint: &ResolvedPaint,
        shader_data: Option<&PaintData>,
        surface: (u32, u32),
        content: u64,
    ) {
        let prepared = path::prepare_gpu(
            local.elements(),
            self.transform,
            (f64::from(surface.0), f64::from(surface.1)),
        );
        self.emit_gpu_path(rule, content, prepared, paint, shader_data, surface);
    }

    /// Consume the same encoded path whose bounds the route selector
    /// inspected. The coverage entry is retained by its
    /// `path::CoverageKey` (water-rs/waterui#3081): see `GpuDraw::new`.
    fn emit_gpu_path(
        &mut self,
        rule: FillRule,
        content: u64,
        prepared: path::GpuPath,
        paint: &ResolvedPaint,
        shader_data: Option<&PaintData>,
        surface: (u32, u32),
    ) {
        let bound = prepared.bound;
        if bound.empty {
            return;
        }
        let mut template = self.gpu_template(paint, shader_data);
        template.bounds = bound.rect;
        self.set_variant(&template);
        let draw = glyph::GpuDraw::new(content, rule as u32, self.transform, prepared, surface);
        self.push_gpu_draw(&template, Arc::new(draw));
    }

    /// Re-places a retained GPU leaf whose layer moved by a translation
    /// alone (water-rs/waterui#3081): its anchor bounds, its template's
    /// translation and its draw record are rewritten in place from the
    /// retained geometry, and the caller composes it like a hit. No
    /// curve is re-encoded, no content is hashed and the retained
    /// storage does not grow, so an animated translation costs what the
    /// placement itself costs. Returns `false` — leaving the emission
    /// untouched for an ordinary realization — when the new placement
    /// changes what the leaf emits: a shader paint, which reads device
    /// bounds; an empty grid; or an automatic-route path the route
    /// predicate no longer admits there.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "surface sizes fit u32"
    )]
    fn replace_gpu_leaf(
        &self,
        op: &Op,
        emission: &mut Emission,
        storage: &mut EmissionStorage,
    ) -> bool {
        let (Op::Path { local, paint, .. }
        | Op::Convex { local, paint, .. }
        | Op::Polyline { local, paint, .. }) = op
        else {
            unreachable!("only a path leaf emits a GPU draw")
        };
        if matches!(paint, ResolvedPaint::Shader(_)) {
            return false;
        }
        let gpu = emission.gpu.as_mut().expect("a GPU emission has a draw");
        let raster = self.transform * *local;
        let [.., e, f] = raster.as_coeffs();
        let bound = gpu.path.bound_at(
            Vec2::new(e, f),
            (f64::from(self.width), f64::from(self.height)),
        );
        if bound.empty {
            return false;
        }
        if self.coverage_route == path::CoverageRoute::Automatic {
            let grid = [bound.grid_w, bound.grid_h];
            let window = *emission
                .gpu_route
                .get_or_insert_with(|| self.route_window(&gpu.path, grid));
            if !window
                .decision(grid)
                .unwrap_or_else(|| self.automatic_gpu(&gpu.path, &bound))
                || (self.gpu_draws != 0 && !self.gpu_arena_fits(&bound, None))
            {
                return false;
            }
        }
        debug_assert_eq!(emission.instances.len(), 1, "a GPU emission is its anchor");
        storage.instances[emission.instances.start].bounds = bound.rect;
        let [a0, a1, a2, a3, a4, a5, ..] = affine(raster);
        storage.templates[emission.template].affine = [a0, a1, a2, a3, a4, a5];
        let surface = (self.width as u32, self.height as u32);
        // Last frame's pending list released its share at apply, so the
        // record is rewritten where it lies; a share still held by this
        // frame's pending list keeps its record and this leaf takes a
        // new one.
        match Arc::get_mut(gpu) {
            Some(record) => record.place(raster, bound, surface),
            None => {
                *gpu = Arc::new(glyph::GpuDraw::new(
                    gpu.key.content(),
                    gpu.rule,
                    raster,
                    gpu.path.clone().with_bound(bound),
                    surface,
                ));
            }
        }
        emission.transform = self.transform;
        true
    }

    /// The automatic route's decisions for `path` on the grid sizes
    /// around a non-empty `anchor`.
    fn route_window(&self, path: &path::GpuPath, anchor: [usize; 2]) -> RouteWindow {
        let mut gpu = 0;
        for dy in 0..3 {
            for dx in 0..3 {
                let bound = path.grid_bound(anchor[0] + dx - 1, anchor[1] + dy - 1);
                gpu |= u16::from(self.automatic_gpu(path, &bound)) << (3 * dy + dx);
            }
        }
        RouteWindow { anchor, gpu }
    }

    /// Push the draw half of a GPU-routed path — shared by
    /// `emit_gpu_path`'s fresh anchor and a retained emission's
    /// restored one. Closes the open CPU segment, pushes the anchor,
    /// then the pending record and its draw range
    /// (water-rs/waterui#3081).
    fn push_gpu_draw(&mut self, anchor: &Instance, draw: Arc<glyph::GpuDraw>) {
        debug_assert!(!self.frame.compact_glyphs.is_active());
        self.end_segment();
        let index = u32::try_from(self.frame.instances.len()).expect("instance index");
        self.frame.instances.push(*anchor);
        if let Some(mask) = self.mask_pending {
            self.mask_patches.push((index, mask));
        }
        if let Some(open) = &mut self.frame.open {
            open.seg_start = index + 1;
            open.has_opaque_interior = true;
            open.vertex_flags |= OPEN_HAS_GPU_PATH;
        }
        let pending = u32::try_from(self.pending.len()).expect("pending count fits u32");
        if self.gpu_draws != 0 {
            self.record_gpu_arena_cold(&draw);
        }
        self.gpu_draws += 1;
        self.pending.push(PendingRaster::GpuPath {
            draw,
            retain: !matches!(self.root_target, Target::Projected(key) if key.picture.is_some()),
        });
        self.push_gpu_range(pending);
    }

    /// The instance template a GPU-routed path shares with `replay`:
    /// every field but the per-instance `bounds`, `uv` and `meta[0]`
    /// kind the classify kernel stamps.
    fn gpu_template(&mut self, paint: &ResolvedPaint, shader_data: Option<&PaintData>) -> Instance {
        let paint = shader_data
            .copied()
            .unwrap_or_else(|| self.resolved_paint(paint));
        let mut template = self.base(KIND_SPAN, affine(self.transform), self.clip);
        self.apply_paint(&mut template, &paint);
        template
    }

    /// Appends a GPU-path draw range: no CPU instances — the coverage
    /// kernels emit them — and the pending record index the apply step
    /// resolves to a compute record.
    fn push_gpu_range(&mut self, pending: u32) {
        let Some(open) = &mut self.frame.open else {
            return;
        };
        open.ranges.push(DrawRange {
            source: open.source,
            image: open.image.clone(),
            mask: open.mask,
            pipeline: open.pipeline,
            variant: open.variant,
            instances: (u32::try_from(self.frame.instances.len()).expect("instance count") - 1)
                ..u32::try_from(self.frame.instances.len()).expect("instance count"),
            gpu: Some(pending),
        });
        open.maybe_coverage &= open.pipeline == PipelineKind::SrcOver
            && matches!(open.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
            && open.source.is_none()
            && open.image.is_none()
            && open.mask.is_none();
    }

    /// All quads in a path group share paint, clip and shader variant. Reserve
    /// and segment once, then write their instances directly into the frame.
    fn replay_quads(
        &mut self,
        template: &Instance,
        quads: impl ExactSizeIterator<Item = ([f32; 4], [f32; 2], u32)>,
        offset: Vec2,
    ) {
        if quads.len() == 0 {
            return;
        }
        self.set_variant(template);
        let first = self.frame.instances.len();
        check_instance_bound(first + quads.len());
        let solid = template.meta[1] == PAINT_SOLID;
        #[expect(
            clippy::float_cmp,
            reason = "exact unit-opacity test avoids libm fmaf on non-FMA targets"
        )]
        let opaque_solid = solid && template.color[3] * template.params[1] == 1.0;
        let mut has_interior = template.meta[0] == KIND_SPAN;
        self.frame
            .instances
            .extend(quads.map(|(rect, [u0, u1], interior)| {
                if interior != 0 && solid {
                    has_interior = true;
                }
                Instance {
                    affine: template.affine,
                    bounds: [
                        f32_f64(f64::from(rect[0]) + offset.x),
                        f32_f64(f64::from(rect[1]) + offset.y),
                        f32_f64(f64::from(rect[2]) + offset.x),
                        f32_f64(f64::from(rect[3]) + offset.y),
                    ],
                    shape: template.shape,
                    inner: template.inner,
                    color: template.color,
                    uv: [u0, u1, template.uv[2], template.uv[3]],
                    params: template.params,
                    meta: if interior != 0 && solid {
                        [KIND_REGION, template.meta[1], interior, template.meta[3]]
                    } else {
                        template.meta
                    },
                }
            }));
        if opaque_solid
            && has_interior
            && let Some(open) = &mut self.frame.open
        {
            open.has_opaque_interior = true;
            open.vertex_flags |= OPEN_HAS_OPAQUE_SPAN;
        }
        if let Some(pending) = self.mask_pending {
            self.mask_patches.extend(
                (first..self.frame.instances.len())
                    .map(|i| (u32::try_from(i).expect("instance index fits u32"), pending)),
            );
        }
    }

    /// A clip with a `Path` shape: the coverage rasterized into an atlas
    /// cell — or, when it exceeds `Atlas::MASK_TEXTURE_TEXELS` or the
    /// atlas cap, a dedicated texture — multiplies every instance drawn
    /// under it. The mask is cached like a path draw: replays cost no
    /// rasterization or storage.
    #[expect(clippy::cast_possible_truncation)]
    #[expect(clippy::cast_sign_loss)]
    #[expect(clippy::cast_precision_loss)]
    #[expect(
        clippy::too_many_lines,
        reason = "atlas and texture storage share the lookup tail"
    )]
    fn with_path_clip(
        &mut self,
        elements: &[PathEl],
        rule: FillRule,
        body: impl FnMut(&mut Self, &GlyphContext<'_>) -> Result<(), RenderError>,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        let surface = (self.width as u32, self.height as u32);
        let pl = path::placement(path::hash_elements(elements, 2), self.transform, surface);
        let stored = 'stored: {
            if let Some(mask) = glyphs
                .atlas
                .mask(pl.key)
                .or_else(|| glyphs.atlas.mask(pl.key_exact()))
            {
                // The mask is re-read through `apply_clip` each frame;
                // its `uv[2..3]` atlas coordinates let the commit's pins
                // recover the shelf — no slot recorded here (#119).
                break 'stored ClipMask::Cell(*mask);
            }
            if let Some(mask) = glyphs
                .atlas
                .mask_texture(pl.key)
                .or_else(|| glyphs.atlas.mask_texture(pl.key_exact()))
            {
                let key = if glyphs.atlas.mask_texture(pl.key).is_some() {
                    pl.key
                } else {
                    pl.key_exact()
                };
                break 'stored ClipMask::Texture(*mask, key);
            }
            let device = pl.raster * BezPath::from_vec(elements.to_vec());
            let (segments, bbox) = path::flatten_segments(&device, path::FLATTEN);
            let Some(coverage) = path::rasterize(
                &segments,
                bbox,
                (f64::from(self.width), f64::from(self.height)),
                rule,
                self.raster_scratch,
            ) else {
                // Clipping to nothing at this offset draws nothing.
                return Ok(());
            };
            self.paths += 1;
            let (Ok(w), Ok(h)) = (u32::try_from(coverage.w), u32::try_from(coverage.h)) else {
                return Err(RenderError::Unsupported(names::PATH_CLIP_TOO_LARGE));
            };
            let texels: Vec<u8> = coverage.data.iter().copied().map(raster::texel).collect();
            let key = if coverage.clipped {
                pl.key_exact()
            } else {
                pl.key
            };
            if let Some(mask) = glyphs.atlas.mask(key) {
                break 'stored ClipMask::Cell(*mask);
            }
            if let Some(mask) = glyphs.atlas.mask_texture(key) {
                break 'stored ClipMask::Texture(*mask, key);
            }
            let mask = MaskCell {
                device: [
                    f32_f64(coverage.x - pl.offset.x),
                    f32_f64(coverage.y - pl.offset.y),
                ],
                // Filled by `Atlas::store_mask` on the render thread; a
                // texture mask's stays `[0, 0]`.
                atlas: [0.0, 0.0],
                size: [w as f32, h as f32],
                rect: [
                    f32_f64(coverage.x - pl.offset.x),
                    f32_f64(coverage.y - pl.offset.y),
                    f32_f64(coverage.x + f64::from(w) - pl.offset.x),
                    f32_f64(coverage.y + f64::from(h) - pl.offset.y),
                ],
                // Filled by `Atlas::place_mask` on the render thread.
                slot: 0,
            };
            if glyphs.atlas.mask_in_atlas(w, h) {
                let pending = u32::try_from(self.pending.len()).expect("pending count fits u32");
                self.pending.push(PendingRaster::Mask {
                    key,
                    mask,
                    w,
                    h,
                    texels,
                });
                ClipMask::Pending(mask, pending)
            } else {
                if !glyphs.atlas.mask_texture_fits(w, h) {
                    return Err(RenderError::Unsupported(names::PATH_CLIP_TOO_LARGE));
                }
                self.pending.push(PendingRaster::MaskTexture {
                    key,
                    mask,
                    w,
                    h,
                    texels,
                });
                ClipMask::Texture(mask, key)
            }
        };
        // Stored mask rects are relative to the placement offset.
        let stored = stored.translated(pl.offset.x, pl.offset.y);
        let mask = stored.cell();
        let rect = Rect::new(
            f64::from(mask.rect[0]),
            f64::from(mask.rect[1]),
            f64::from(mask.rect[2]),
            f64::from(mask.rect[3]),
        );
        let center = rect.center();
        let clip = DeviceClip {
            inv: Affine::translate(Vec2::new(-center.x, -center.y)),
            shape: Shape::rect([f32_f64(rect.width() / 2.0), f32_f64(rect.height() / 2.0)]),
            aligned_rect: Some(rect),
            mask: Some(stored),
        };
        self.run_clipped(clip, body, glyphs)
    }

    #[cold]
    #[inline(never)]
    fn shader_glyph_run(
        &mut self,
        run: &GlyphRun,
        paint: &super::prepared::ResolvedShader,
        glyphs: &GlyphContext<'_>,
        font: &FontData,
    ) -> Result<(), RenderError> {
        let (base_key, quad_scale) = glyph_key_and_scale(run, self.transform);
        let bilinear = use_bilinear_glyph(run.size, self.transform);
        let scaled = bilinear && quad_scale > 1.0;
        let inv_scale = if scaled {
            f32_f64(1.0 / quad_scale).min(1.0)
        } else {
            1.0
        };
        let mut entries = Vec::new();
        let mut bounds = None::<Rect>;
        for (idx, glyph) in run.glyphs.iter().enumerate() {
            let origin = self.transform * Point::new(f64::from(glyph.x), f64::from(glyph.y));
            let ((x, y), fraction, sub) = if bilinear {
                let (ix, fx) = split_bilinear_origin(origin.x);
                let (iy, fy) = split_bilinear_origin(origin.y);
                ((ix, iy), (0.0, 0.0), [fx, fy])
            } else {
                let (pos, frac) = glyph::quantize_position(origin.x, origin.y);
                (pos, frac, [0.0, 0.0])
            };
            let key = base_key.at(glyph.id, fraction);
            let (entry, pending) = if let Some(entry) = glyphs.atlas.get(&key) {
                (entry, None)
            } else if let Some(&pending) = self.anchor_scratch.pending_glyphs.get(&key) {
                (self.pending_glyph_entry(pending), Some(pending))
            } else {
                self.run_misses |= 2;
                self.prepare_run_glyphs(run, font, base_key, idx, None, glyphs)?;
                let pending = self.anchor_scratch.pending_glyphs[&key];
                (self.pending_glyph_entry(pending), Some(pending))
            };
            if entry.w == 0 || entry.h == 0 {
                continue;
            }
            let (rect, sub) = if scaled {
                let ([x0, y0, x1, y1], sub) =
                    scaled_bilinear_quad(origin.x, origin.y, entry, quad_scale);
                (
                    Rect::new(f64::from(x0), f64::from(y0), f64::from(x1), f64::from(y1)),
                    sub,
                )
            } else {
                (
                    Rect::from_origin_size(
                        (x + f64::from(entry.left), y + f64::from(entry.top)),
                        (
                            f64::from(entry.w) + f64::from(u8::from(sub[0] > 0.0)),
                            f64::from(entry.h) + f64::from(u8::from(sub[1] > 0.0)),
                        ),
                    ),
                    sub,
                )
            };
            bounds = Some(bounds.map_or(rect, |bounds| bounds.union(rect)));
            entries.push((entry, pending, rect, sub));
        }
        let Some(bounds) = bounds else {
            return Ok(());
        };
        let data = self.shader_paint(
            paint,
            self.transform.inverse().transform_rect_bbox(bounds),
            self.transform,
        )?;
        let mut inst = self.base(KIND_GLYPH, affine(self.transform), self.clip);
        inst.shape.aspect = inv_scale;
        self.apply_paint(&mut inst, &data);
        for (entry, pending, rect, sub) in entries {
            inst.bounds = [
                f32_f64(rect.x0),
                f32_f64(rect.y0),
                f32_f64(rect.x1),
                f32_f64(rect.y1),
            ];
            inst.shape.half = sub;
            inst.uv = [f32::from(entry.x), f32::from(entry.y), 0.0, 0.0];
            self.push_instance(&inst);
            if let Some(pending) = pending {
                let patch = (instance_index(self.frame.instances.len() - 1), pending, 0);
                self.emission_patches.push(patch);
                self.cell_patches.push(patch);
            }
        }
        Ok(())
    }

    /// `Glyphs`: rasterize missing atlas entries and emit one quad per
    /// glyph.
    fn glyph_run(
        &mut self,
        run: &GlyphRun,
        paint: &ResolvedPaint,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        self.glyph_run_inner(run, paint, glyphs, None, None)
    }

    /// Conservative surface-viewport visibility classification for a default-
    /// variation glyph run using the font's `head` bounding box.
    #[inline]
    #[expect(
        clippy::suboptimal_flops,
        reason = "avoid libm fma on baseline x86-64 in per-run glyph visibility fast path"
    )]
    fn glyph_run_visibility(
        font: &FontData,
        run: &GlyphRun,
        transform: Affine,
        visible: Option<Rect>,
    ) -> GlyphVisibility {
        let Some(visible) = visible else {
            return GlyphVisibility::AllVisible;
        };
        if run.glyphs.is_empty() {
            return GlyphVisibility::AllVisible;
        }
        let [sx, ky, kx, sy, tx, ty] = transform.as_coeffs();
        if ky == 0.0 && kx == 0.0 {
            let first = &run.glyphs[0];
            let fx = sx * f64::from(first.x) + tx;
            let fy = sy * f64::from(first.y) + ty;
            if fx >= visible.x0 && fx <= visible.x1 && fy >= visible.y0 && fy <= visible.y1 {
                if run.glyphs.len() < 32 {
                    return GlyphVisibility::AllVisible;
                }
                let last = &run.glyphs[run.glyphs.len() - 1];
                let lx = sx * f64::from(last.x) + tx;
                let ly = sy * f64::from(last.y) + ty;
                if lx >= visible.x0 && lx <= visible.x1 && ly >= visible.y0 && ly <= visible.y1 {
                    return GlyphVisibility::AllVisible;
                }
            }
        }
        Self::glyph_run_visibility_slow(font, run, transform, visible)
    }

    #[cold]
    #[inline(never)]
    #[expect(
        clippy::suboptimal_flops,
        reason = "avoid libm fma on baseline x86-64 when transforming axis-aligned glyph run bounds"
    )]
    fn glyph_run_visibility_slow(
        font: &FontData,
        run: &GlyphRun,
        transform: Affine,
        visible: Rect,
    ) -> GlyphVisibility {
        // 2.5 px margin covers subpixel quantization rounding (<= 0.5 px),
        // integer snapping (<= 1.0 px), and the 1 px atlas apron.
        const PAD: f64 = 2.5;
        if !run.coords.iter().all(|c| *c == 0)
            || font.units_per_em == 0
            || !run.size.is_finite()
            || run.size <= 0.0
        {
            return GlyphVisibility::AllVisible;
        }
        let fb = font.default_bounds;
        if !fb.x0.is_finite()
            || !fb.y0.is_finite()
            || !fb.x1.is_finite()
            || !fb.y1.is_finite()
            || fb.x1 <= fb.x0
            || fb.y1 <= fb.y0
        {
            return GlyphVisibility::AllVisible;
        }
        let first = run.glyphs[0];
        if !first.x.is_finite() || !first.y.is_finite() {
            return GlyphVisibility::AllVisible;
        }
        let scale = f64::from(run.size) / f64::from(font.units_per_em);
        let (bx0, bx1, by0, by1) = (fb.x0 * scale, fb.x1 * scale, -fb.y1 * scale, -fb.y0 * scale);
        let [sx, ky, kx, sy, tx, ty] = transform.as_coeffs();
        let axis_aligned = ky == 0.0 && kx == 0.0;
        let rect_dev = |local: Rect| {
            if axis_aligned {
                let x0 = sx * local.x0 + tx;
                let x1 = sx * local.x1 + tx;
                let y0 = sy * local.y0 + ty;
                let y1 = sy * local.y1 + ty;
                Rect::new(
                    x0.min(x1) - PAD,
                    y0.min(y1) - PAD,
                    x0.max(x1) + PAD,
                    y0.max(y1) + PAD,
                )
            } else {
                Self::device_bbox_fast(transform, local).inflate(PAD, PAD)
            }
        };
        let rect_inside = |r: Rect| {
            r.x0 >= visible.x0 && r.y0 >= visible.y0 && r.x1 <= visible.x1 && r.y1 <= visible.y1
        };
        let (mut ox0, mut oy0, mut ox1, mut oy1) = (first.x, first.y, first.x, first.y);
        for g in &run.glyphs[1..] {
            ox0 = ox0.min(g.x);
            oy0 = oy0.min(g.y);
            ox1 = ox1.max(g.x);
            oy1 = oy1.max(g.y);
        }
        if !ox0.is_finite() || !oy0.is_finite() || !ox1.is_finite() || !oy1.is_finite() {
            return GlyphVisibility::AllVisible;
        }
        let local = Rect::new(
            f64::from(ox0) + bx0,
            f64::from(oy0) + by0,
            f64::from(ox1) + bx1,
            f64::from(oy1) + by1,
        );
        let dev = rect_dev(local);
        if dev.intersect(visible).is_zero_area() {
            return GlyphVisibility::Culled;
        }
        if rect_inside(dev) {
            return GlyphVisibility::AllVisible;
        }
        if axis_aligned {
            let (dx0, dx1) = ((sx * bx0).min(sx * bx1), (sx * bx0).max(sx * bx1));
            let (dy0, dy1) = ((sy * by0).min(sy * by1), (sy * by0).max(sy * by1));
            GlyphVisibility::OriginBounds([
                visible.x0 - dx1 - PAD,
                visible.x1 - dx0 + PAD,
                visible.y0 - dy1 - PAD,
                visible.y1 - dy0 + PAD,
            ])
        } else {
            GlyphVisibility::AllVisible
        }
    }

    #[cold]
    #[inline(never)]
    fn strike_atlas_fallback(
        atlas: &glyph::Atlas,
        base_key: &glyph::GlyphKey,
        glyph_id: u32,
        bin: u8,
    ) -> Option<glyph::Entry> {
        const FRAC_BINS: [f32; 4] = [0.0, 0.25, 0.5, 0.75];
        atlas.get(&base_key.at(
            glyph_id,
            (
                FRAC_BINS[usize::from(bin >> 2)],
                FRAC_BINS[usize::from(bin & 3)],
            ),
        ))
    }

    #[expect(
        clippy::too_many_lines,
        clippy::suboptimal_flops,
        reason = "inlined axis-aligned subpixel quantization and strike L1 lookup; avoiding libm fma on baseline x86-64"
    )]
    fn glyph_run_inner<'a>(
        &mut self,
        run: &GlyphRun,
        paint: &ResolvedPaint,
        glyphs: &GlyphContext<'a>,
        stream_tail: Option<(&[cherenkov::Command], &[Affine])>,
        run_cache: Option<&mut StreamGlyphCacheTable<'a>>,
    ) -> Result<(), RenderError> {
        const FRAC_BINS: [f32; 4] = [0.0, 0.25, 0.5, 0.75];
        let font_raw = run.font.raw();
        let size_bits = run.size.to_bits();
        let cacheable = run.coords.is_empty();
        let (font, base_key, strike, bilinear, quad_scale) = if let Some(table) = run_cache {
            if cacheable && let Some(c) = table.get(font_raw, size_bits) {
                (c.font, c.base_key, c.strike, c.bilinear, c.quad_scale)
            } else {
                let font = glyphs.fonts.get(&font_raw).ok_or_else(|| {
                    RenderError::Font(format!("unregistered font {:?}", run.font))
                })?;
                let (base_key, quad_scale) = glyph_key_and_scale(run, self.transform);
                let strike = glyphs.atlas.strike(&base_key);
                let bilinear = use_bilinear_glyph(run.size, self.transform);
                if cacheable {
                    table.insert(StreamGlyphCache {
                        font_raw,
                        size_bits,
                        font,
                        base_key,
                        strike,
                        bilinear,
                        quad_scale,
                    });
                }
                (font, base_key, strike, bilinear, quad_scale)
            }
        } else {
            let font = glyphs
                .fonts
                .get(&font_raw)
                .ok_or_else(|| RenderError::Font(format!("unregistered font {:?}", run.font)))?;
            let (base_key, quad_scale) = glyph_key_and_scale(run, self.transform);
            let strike = glyphs.atlas.strike(&base_key);
            let bilinear = use_bilinear_glyph(run.size, self.transform);
            (font, base_key, strike, bilinear, quad_scale)
        };
        let scaled = bilinear && quad_scale > 1.0;
        let inv_scale = if scaled {
            f32_f64(1.0 / quad_scale).min(1.0)
        } else {
            1.0
        };
        let visible = self.is_surface_pass().then(|| self.visible_rect());
        let origin_cull = match Self::glyph_run_visibility(font, run, self.transform, visible) {
            GlyphVisibility::Culled => {
                if stream_tail.is_some() && run.glyphs.iter().any(|g| g.transform.is_some()) {
                    self.stream_needs_retained = true;
                }
                return Ok(());
            }
            GlyphVisibility::AllVisible => None,
            GlyphVisibility::OriginBounds(bounds) => Some(bounds),
        };
        if let ResolvedPaint::Shader(shader) = paint {
            if self.frame.compact_glyphs.is_active() {
                self.frame.materialize_compact_glyphs();
            }
            return self.shader_glyph_run(run, shader, glyphs, font);
        }
        if self.frame.compact_glyphs.is_active() {
            let [_, ky, kx, _, _, _] = self.transform.as_coeffs();
            if ky == 0.0
                && kx == 0.0
                && !scaled
                && (!bilinear || (self.width < 65536.0 && self.height < 65536.0))
                && !font.has_colr
                && !font.has_bitmap
                && matches!(run.style, cherenkov::GlyphStyle::Fill)
                && self.clip.is_none()
                && self.mask_pending.is_none()
                && let ResolvedPaint::Solid(color) = paint
            {
                return if bilinear {
                    self.glyph_run_compact_bilinear(
                        run,
                        *color,
                        font,
                        base_key,
                        strike,
                        origin_cull,
                        glyphs,
                        stream_tail,
                    )
                } else {
                    self.glyph_run_compact(
                        run,
                        *color,
                        font,
                        base_key,
                        strike,
                        origin_cull,
                        glyphs,
                        stream_tail,
                    )
                };
            }
            self.frame.materialize_compact_glyphs();
        }
        let glyph_affine = if matches!(paint, ResolvedPaint::Solid(_)) {
            [0.0; 8]
        } else {
            affine(self.transform)
        };
        let mut inst = self.base(KIND_GLYPH, glyph_affine, self.clip);
        inst.shape.aspect = inv_scale;
        let mut inst_ready = false;
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let first = self.frame.instances.len();
        check_instance_bound(first + run.glyphs.len());
        self.frame.instances.reserve(run.glyphs.len());
        let [sx, ky, kx, sy, tx, ty] = self.transform.as_coeffs();
        let axis_aligned = ky == 0.0 && kx == 0.0;
        let sx4 = sx * 4.0;
        let tx4 = tx * 4.0 + 0.5;
        let sy4 = sy * 4.0;
        let ty4 = ty * 4.0 + 0.5;
        let mut last_gy = f32::NAN;
        let mut cached_int_y = 0.0_f64;
        let mut cached_fy_bin = 0_u8;
        let mut cached_fy_sub = 0.0_f32;
        let mut start_idx = 0_usize;
        if axis_aligned
            && self.clip.is_none()
            && self.mask_pending.is_none()
            && let (ResolvedPaint::Solid(color), Some(strike)) = (paint, strike)
        {
            self.set_image(None);
            inst.color = *color;
            inst.meta[1] = PAINT_SOLID;
            inst.meta[2] = u32::try_from(self.frame.stops.len()).expect("stop count fits u32");
            let want_first = self.frame.instances.is_capturing_first();
            let dst_ptr = self.frame.instances.spare_ptr();
            let mut out_n = 0_usize;
            let mut first_sig: Option<std::num::NonZeroU64> = None;
            if bilinear {
                let mut cached_dev_y = 0.0_f64;
                for (idx, glyph) in run.glyphs.iter().enumerate() {
                    if stream_tail.is_some() && glyph.transform.is_some() {
                        self.stream_needs_retained = true;
                        return Ok(());
                    }
                    let ox = sx * f64::from(glyph.x) + tx;
                    if glyph.y.to_bits() != last_gy.to_bits() {
                        cached_dev_y = sy * f64::from(glyph.y) + ty;
                        if !scaled {
                            let (iy, fy) = split_bilinear_origin(cached_dev_y);
                            cached_int_y = iy;
                            cached_fy_sub = fy;
                        }
                        last_gy = glyph.y;
                    }
                    if let Some([cx0, cx1, cy0, cy1]) = origin_cull
                        && (ox < cx0 || ox > cx1 || cached_dev_y < cy0 || cached_dev_y > cy1)
                    {
                        start_idx = idx + 1;
                        continue;
                    }
                    let Some(entry) = strike.get(glyph.id, 0).or_else(|| {
                        Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, 0)
                    }) else {
                        start_idx = idx;
                        break;
                    };
                    start_idx = idx + 1;
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let (bounds, sub) = if scaled {
                        scaled_bilinear_quad(ox, cached_dev_y, entry, quad_scale)
                    } else {
                        let (ix, fx) = split_bilinear_origin(ox);
                        let x0 = f32_f64(ix + f64::from(entry.left));
                        let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                        let x1 = x0 + f32::from(entry.w) + f32::from(u8::from(fx > 0.0));
                        let y1 = y0 + f32::from(entry.h) + f32::from(u8::from(cached_fy_sub > 0.0));
                        ([x0, y0, x1, y1], [fx, cached_fy_sub])
                    };
                    min_x = min_x.min(bounds[0]);
                    min_y = min_y.min(bounds[1]);
                    max_x = max_x.max(bounds[2]);
                    max_y = max_y.max(bounds[3]);
                    inst.bounds = bounds;
                    inst.shape.half = sub;
                    inst.uv[0] = f32::from(entry.x);
                    inst.uv[1] = f32::from(entry.y);
                    if want_first && out_n == 0 {
                        first_sig = Some(if scaled {
                            super::damage::instance_signature(&inst, &self.frame.stops)
                        } else {
                            super::damage::compact_glyph_signature(
                                bounds, sub, *color, entry.x, entry.y,
                            )
                        });
                    }
                    // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                    unsafe {
                        dst_ptr.add(out_n).write(inst);
                    }
                    out_n += 1;
                }
            } else {
                inst.shape.half = [0.0, 0.0];
                #[cfg(target_arch = "aarch64")]
                let mut cached_iy_i64 = 0_i64;
                #[cfg(target_arch = "aarch64")]
                let mut cached_iy_fast = false;
                let mut cached_qy_raw = 0.0_f64;
                if let Some([cx0, cx1, cy0, cy1]) = origin_cull.map(|[cx0, cx1, cy0, cy1]| {
                    [
                        cx0 * 4.0 + 0.5,
                        cx1 * 4.0 + 0.5,
                        cy0 * 4.0 + 0.5,
                        cy1 * 4.0 + 0.5,
                    ]
                }) {
                    #[cfg(target_arch = "aarch64")]
                    let tmpl_f32 = std::ptr::from_ref(&inst).cast::<f32>();
                    #[cfg(target_arch = "aarch64")]
                    // SAFETY: `aarch64` NEON is always available and `Instance` layout is 11 × 16 bytes.
                    let (v_zero, v_shp0, v_shp1, v_color, v_params, v_meta) = unsafe {
                        use std::arch::aarch64::{vdupq_n_f32, vld1q_f32};
                        const {
                            assert!(std::mem::size_of::<Instance>() == 176);
                            assert!(std::mem::offset_of!(Instance, affine) == 0);
                            assert!(std::mem::offset_of!(Instance, bounds) == 32);
                            assert!(std::mem::offset_of!(Instance, shape) == 48);
                            assert!(std::mem::offset_of!(Instance, inner) == 80);
                            assert!(std::mem::offset_of!(Instance, color) == 112);
                            assert!(std::mem::offset_of!(Instance, uv) == 128);
                            assert!(std::mem::offset_of!(Instance, params) == 144);
                            assert!(std::mem::offset_of!(Instance, meta) == 160);
                        }
                        (
                            vdupq_n_f32(0.0),
                            vld1q_f32(tmpl_f32.add(12)),
                            vld1q_f32(tmpl_f32.add(16)),
                            vld1q_f32(tmpl_f32.add(28)),
                            vld1q_f32(tmpl_f32.add(36)),
                            vld1q_f32(tmpl_f32.add(40)),
                        )
                    };
                    for (idx, glyph) in run.glyphs.iter().enumerate() {
                        if stream_tail.is_some() && glyph.transform.is_some() {
                            self.stream_needs_retained = true;
                            return Ok(());
                        }
                        let qx_raw = sx4 * f64::from(glyph.x) + tx4;
                        if glyph.y.to_bits() != last_gy.to_bits() {
                            cached_qy_raw = sy4 * f64::from(glyph.y) + ty4;
                            let qy = cached_qy_raw.floor();
                            #[expect(
                                clippy::cast_possible_truncation,
                                clippy::cast_precision_loss,
                                clippy::cast_sign_loss,
                                reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                            )]
                            if qy.abs() < 4.5e15 {
                                let qyi = qy as i64;
                                cached_int_y = (qyi >> 2) as f64;
                                cached_fy_bin = (qyi & 3) as u8;
                            } else {
                                cached_int_y = (qy * 0.25).floor();
                                cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                            }
                            last_gy = glyph.y;
                        }
                        if qx_raw < cx0
                            || qx_raw > cx1
                            || cached_qy_raw < cy0
                            || cached_qy_raw > cy1
                        {
                            start_idx = idx + 1;
                            continue;
                        }
                        let qx = qx_raw.floor();
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            clippy::cast_sign_loss,
                            reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                        )]
                        let (ix, fx_bin) = if qx.abs() < 4.5e15 {
                            let qxi = qx as i64;
                            ((qxi >> 2) as f64, (qxi & 3) as u8)
                        } else {
                            let ix = (qx * 0.25).floor();
                            (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
                        };
                        let bin = (fx_bin << 2) | cached_fy_bin;
                        let Some(entry) = strike.get(glyph.id, bin).or_else(|| {
                            Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, bin)
                        }) else {
                            start_idx = idx;
                            break;
                        };
                        start_idx = idx + 1;
                        if entry.w == 0 || entry.h == 0 {
                            continue;
                        }
                        let x0 = f32_f64(ix + f64::from(entry.left));
                        let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                        let x1 = x0 + f32::from(entry.w);
                        let y1 = y0 + f32::from(entry.h);
                        min_x = min_x.min(x0);
                        min_y = min_y.min(y0);
                        max_x = max_x.max(x1);
                        max_y = max_y.max(y1);
                        let b = [x0, y0, x1, y1];
                        let uv_xy = [f32::from(entry.x), f32::from(entry.y), 0.0, 0.0];
                        if want_first && out_n == 0 {
                            first_sig = Some(super::damage::compact_glyph_signature(
                                b,
                                [0.0, 0.0],
                                *color,
                                entry.x,
                                entry.y,
                            ));
                        }
                        #[cfg(target_arch = "aarch64")]
                        // SAFETY: `out_n < run.glyphs.len() <= spare capacity` and `Instance` layout is 11 × 16 bytes.
                        unsafe {
                            use std::arch::aarch64::{vld1q_f32, vst1q_f32};
                            let dst = dst_ptr.add(out_n).cast::<f32>();
                            vst1q_f32(dst, v_zero);
                            vst1q_f32(dst.add(4), v_zero);
                            vst1q_f32(dst.add(8), vld1q_f32(b.as_ptr()));
                            vst1q_f32(dst.add(12), v_shp0);
                            vst1q_f32(dst.add(16), v_shp1);
                            vst1q_f32(dst.add(20), v_shp0);
                            vst1q_f32(dst.add(24), v_shp1);
                            vst1q_f32(dst.add(28), v_color);
                            vst1q_f32(dst.add(32), vld1q_f32(uv_xy.as_ptr()));
                            vst1q_f32(dst.add(36), v_params);
                            vst1q_f32(dst.add(40), v_meta);
                        }
                        #[cfg(not(target_arch = "aarch64"))]
                        {
                            inst.bounds = b;
                            inst.uv[0] = uv_xy[0];
                            inst.uv[1] = uv_xy[1];
                            // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                            unsafe {
                                dst_ptr.add(out_n).write(inst);
                            }
                        }
                        out_n += 1;
                    }
                } else {
                    #[cfg(target_arch = "aarch64")]
                    let mut idx = 0_usize;
                    #[cfg(target_arch = "aarch64")]
                    {
                        use std::arch::aarch64::{
                            vaddq_f64, vcvtq_s64_f64, vdupq_n_f32, vdupq_n_f64, vgetq_lane_f32,
                            vgetq_lane_f64, vgetq_lane_s64, vld1q_f32, vld1q_f64, vmaxq_f32,
                            vminq_f32, vmulq_f64, vrndmq_f64, vst1q_f32,
                        };
                        if let Some(first_g) = run.glyphs.first() {
                            let qy = (sy4 * f64::from(first_g.y) + ty4).floor();
                            #[expect(
                                clippy::cast_possible_truncation,
                                clippy::cast_precision_loss,
                                clippy::cast_sign_loss,
                                reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                            )]
                            if qy.abs() < 4.5e15 {
                                let qyi = qy as i64;
                                cached_iy_i64 = qyi >> 2;
                                cached_int_y = cached_iy_i64 as f64;
                                cached_fy_bin = (qyi & 3) as u8;
                                cached_iy_fast = true;
                            } else {
                                cached_int_y = (qy * 0.25).floor();
                                cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                                cached_iy_fast = false;
                            }
                            last_gy = first_g.y;
                        }
                        let last_gy_bits = last_gy.to_bits();
                        if cached_iy_fast && run.glyphs.len() >= 2 {
                            const {
                                assert!(std::mem::size_of::<Instance>() == 176);
                                assert!(std::mem::offset_of!(Instance, affine) == 0);
                                assert!(std::mem::offset_of!(Instance, bounds) == 32);
                                assert!(std::mem::offset_of!(Instance, shape) == 48);
                                assert!(std::mem::offset_of!(Instance, inner) == 80);
                                assert!(std::mem::offset_of!(Instance, color) == 112);
                                assert!(std::mem::offset_of!(Instance, uv) == 128);
                                assert!(std::mem::offset_of!(Instance, params) == 144);
                                assert!(std::mem::offset_of!(Instance, meta) == 160);
                            }
                            // SAFETY: `aarch64` NEON is always available, `gx` has 2 `f64`s,
                            // and `Instance` layout is 11 × 16 bytes verified above.
                            unsafe {
                                let tmpl_f32 = std::ptr::from_ref(&inst).cast::<f32>();
                                let v_zero = vdupq_n_f32(0.0);
                                let v_shp0 = vld1q_f32(tmpl_f32.add(12));
                                let v_shp1 = vld1q_f32(tmpl_f32.add(16));
                                let v_color = vld1q_f32(tmpl_f32.add(28));
                                let v_params = vld1q_f32(tmpl_f32.add(36));
                                let v_meta = vld1q_f32(tmpl_f32.add(40));
                                let mut v_min = vdupq_n_f32(f32::INFINITY);
                                let mut v_max = vdupq_n_f32(f32::NEG_INFINITY);
                                let sx4_v = vdupq_n_f64(sx4);
                                let tx4_v = vdupq_n_f64(tx4);
                                while idx + 1 < run.glyphs.len() {
                                    let g0 = &run.glyphs[idx];
                                    let g1 = &run.glyphs[idx + 1];
                                    if stream_tail.is_some()
                                        && (g0.transform.is_some() || g1.transform.is_some())
                                    {
                                        self.stream_needs_retained = true;
                                        return Ok(());
                                    }
                                    if g0.y.to_bits() != last_gy_bits
                                        || g1.y.to_bits() != last_gy_bits
                                    {
                                        break;
                                    }
                                    let gx = [f64::from(g0.x), f64::from(g1.x)];
                                    let qx_v = vrndmq_f64(vaddq_f64(
                                        vmulq_f64(sx4_v, vld1q_f64(gx.as_ptr())),
                                        tx4_v,
                                    ));
                                    let qx0 = vgetq_lane_f64::<0>(qx_v);
                                    let qx1 = vgetq_lane_f64::<1>(qx_v);
                                    if !(qx0.abs() < 4.5e15 && qx1.abs() < 4.5e15) {
                                        break;
                                    }
                                    let int_v = vcvtq_s64_f64(qx_v);
                                    let ix_q0 = vgetq_lane_s64::<0>(int_v);
                                    let ix_q1 = vgetq_lane_s64::<1>(int_v);
                                    #[expect(clippy::cast_sign_loss, reason = "(& 3) is 0..=3")]
                                    let bin0 = (((ix_q0 & 3) as u8) << 2) | cached_fy_bin;
                                    #[expect(clippy::cast_sign_loss, reason = "(& 3) is 0..=3")]
                                    let bin1 = (((ix_q1 & 3) as u8) << 2) | cached_fy_bin;
                                    let e0 = strike.get(g0.id, bin0).or_else(|| {
                                        Self::strike_atlas_fallback(
                                            glyphs.atlas,
                                            &base_key,
                                            g0.id,
                                            bin0,
                                        )
                                    });
                                    let e1 = strike.get(g1.id, bin1).or_else(|| {
                                        Self::strike_atlas_fallback(
                                            glyphs.atlas,
                                            &base_key,
                                            g1.id,
                                            bin1,
                                        )
                                    });
                                    let (Some(e0), Some(e1)) = (e0, e1) else {
                                        break;
                                    };
                                    #[expect(
                                        clippy::cast_precision_loss,
                                        reason = "pixel glyph coordinates fit exact f32 integer range"
                                    )]
                                    if e0.w != 0 && e0.h != 0 {
                                        let x0 = ((ix_q0 >> 2) + i64::from(e0.left)) as f32;
                                        let y0 = (cached_iy_i64 + i64::from(e0.top)) as f32;
                                        let x1 = x0 + f32::from(e0.w);
                                        let y1 = y0 + f32::from(e0.h);
                                        let b = [x0, y0, x1, y1];
                                        let vb = vld1q_f32(b.as_ptr());
                                        v_min = vminq_f32(v_min, vb);
                                        v_max = vmaxq_f32(v_max, vb);
                                        let uv_xy = [f32::from(e0.x), f32::from(e0.y), 0.0, 0.0];
                                        if want_first && out_n == 0 {
                                            first_sig =
                                                Some(super::damage::compact_glyph_signature(
                                                    b,
                                                    [0.0, 0.0],
                                                    *color,
                                                    e0.x,
                                                    e0.y,
                                                ));
                                        }
                                        let dst = dst_ptr.add(out_n).cast::<f32>();
                                        vst1q_f32(dst, v_zero);
                                        vst1q_f32(dst.add(4), v_zero);
                                        vst1q_f32(dst.add(8), vb);
                                        vst1q_f32(dst.add(12), v_shp0);
                                        vst1q_f32(dst.add(16), v_shp1);
                                        vst1q_f32(dst.add(20), v_shp0);
                                        vst1q_f32(dst.add(24), v_shp1);
                                        vst1q_f32(dst.add(28), v_color);
                                        vst1q_f32(dst.add(32), vld1q_f32(uv_xy.as_ptr()));
                                        vst1q_f32(dst.add(36), v_params);
                                        vst1q_f32(dst.add(40), v_meta);
                                        out_n += 1;
                                    }
                                    #[expect(
                                        clippy::cast_precision_loss,
                                        reason = "pixel glyph coordinates fit exact f32 integer range"
                                    )]
                                    if e1.w != 0 && e1.h != 0 {
                                        let x0 = ((ix_q1 >> 2) + i64::from(e1.left)) as f32;
                                        let y0 = (cached_iy_i64 + i64::from(e1.top)) as f32;
                                        let x1 = x0 + f32::from(e1.w);
                                        let y1 = y0 + f32::from(e1.h);
                                        let b = [x0, y0, x1, y1];
                                        let vb = vld1q_f32(b.as_ptr());
                                        v_min = vminq_f32(v_min, vb);
                                        v_max = vmaxq_f32(v_max, vb);
                                        let uv_xy = [f32::from(e1.x), f32::from(e1.y), 0.0, 0.0];
                                        if want_first && out_n == 0 {
                                            first_sig =
                                                Some(super::damage::compact_glyph_signature(
                                                    b,
                                                    [0.0, 0.0],
                                                    *color,
                                                    e1.x,
                                                    e1.y,
                                                ));
                                        }
                                        let dst = dst_ptr.add(out_n).cast::<f32>();
                                        vst1q_f32(dst, v_zero);
                                        vst1q_f32(dst.add(4), v_zero);
                                        vst1q_f32(dst.add(8), vb);
                                        vst1q_f32(dst.add(12), v_shp0);
                                        vst1q_f32(dst.add(16), v_shp1);
                                        vst1q_f32(dst.add(20), v_shp0);
                                        vst1q_f32(dst.add(24), v_shp1);
                                        vst1q_f32(dst.add(28), v_color);
                                        vst1q_f32(dst.add(32), vld1q_f32(uv_xy.as_ptr()));
                                        vst1q_f32(dst.add(36), v_params);
                                        vst1q_f32(dst.add(40), v_meta);
                                        out_n += 1;
                                    }
                                    idx += 2;
                                    start_idx = idx;
                                }
                                min_x = min_x.min(vgetq_lane_f32::<0>(v_min));
                                min_y = min_y.min(vgetq_lane_f32::<1>(v_min));
                                max_x = max_x.max(vgetq_lane_f32::<2>(v_max));
                                max_y = max_y.max(vgetq_lane_f32::<3>(v_max));
                            }
                        }
                    }
                    #[cfg(not(target_arch = "aarch64"))]
                    let idx = 0_usize;
                    for (idx, glyph) in run.glyphs.iter().enumerate().skip(idx) {
                        if stream_tail.is_some() && glyph.transform.is_some() {
                            self.stream_needs_retained = true;
                            return Ok(());
                        }
                        let qx = (sx4 * f64::from(glyph.x) + tx4).floor();
                        if glyph.y.to_bits() != last_gy.to_bits() {
                            let qy = (sy4 * f64::from(glyph.y) + ty4).floor();
                            #[expect(
                                clippy::cast_possible_truncation,
                                clippy::cast_precision_loss,
                                clippy::cast_sign_loss,
                                reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                            )]
                            if qy.abs() < 4.5e15 {
                                let qyi = qy as i64;
                                cached_int_y = (qyi >> 2) as f64;
                                cached_fy_bin = (qyi & 3) as u8;
                            } else {
                                cached_int_y = (qy * 0.25).floor();
                                cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                            }
                            last_gy = glyph.y;
                        }
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            clippy::cast_sign_loss,
                            reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                        )]
                        let (ix, fx_bin) = if qx.abs() < 4.5e15 {
                            let qxi = qx as i64;
                            ((qxi >> 2) as f64, (qxi & 3) as u8)
                        } else {
                            let ix = (qx * 0.25).floor();
                            (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
                        };
                        let bin = (fx_bin << 2) | cached_fy_bin;
                        let Some(entry) = strike.get(glyph.id, bin).or_else(|| {
                            Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, bin)
                        }) else {
                            start_idx = idx;
                            break;
                        };
                        start_idx = idx + 1;
                        if entry.w == 0 || entry.h == 0 {
                            continue;
                        }
                        let x0 = f32_f64(ix + f64::from(entry.left));
                        let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                        let x1 = x0 + f32::from(entry.w);
                        let y1 = y0 + f32::from(entry.h);
                        min_x = min_x.min(x0);
                        min_y = min_y.min(y0);
                        max_x = max_x.max(x1);
                        max_y = max_y.max(y1);
                        inst.bounds = [x0, y0, x1, y1];
                        inst.uv[0] = f32::from(entry.x);
                        inst.uv[1] = f32::from(entry.y);
                        if want_first && out_n == 0 {
                            first_sig = Some(super::damage::compact_glyph_signature(
                                [x0, y0, x1, y1],
                                [0.0, 0.0],
                                *color,
                                entry.x,
                                entry.y,
                            ));
                        }
                        // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                        unsafe {
                            dst_ptr.add(out_n).write(inst);
                        }
                        out_n += 1;
                    }
                }
            }
            if out_n > 0 {
                // SAFETY: `dst_ptr[..out_n]` was initialized in-bounds after `reserve(run.glyphs.len())`.
                unsafe {
                    self.frame.instances.set_len(first + out_n);
                }
                if want_first {
                    self.frame
                        .instances
                        .record_first_sig_if_armed(first_sig, KIND_GLYPH);
                }
                self.set_variant(&inst);
                self.record_instance_kind(&inst);
                inst_ready = true;
            }
            if start_idx == run.glyphs.len() {
                if inst_ready {
                    self.command_bounds = [min_x, min_y, max_x, max_y];
                    if !scaled
                        && (!bilinear || (self.width < 65536.0 && self.height < 65536.0))
                        && !font.has_colr
                        && !font.has_bitmap
                        && matches!(run.style, cherenkov::GlyphStyle::Fill)
                        && self
                            .frame
                            .open
                            .as_ref()
                            .is_some_and(|o| o.pipeline == PipelineKind::SrcOver)
                    {
                        self.frame.compact_glyph_candidates += self.frame.instances.len() - first;
                    }
                }
                return Ok(());
            }
        }
        let mut cached_dev_y = 0.0_f64;
        for (idx, glyph) in run.glyphs.iter().enumerate().skip(start_idx) {
            if stream_tail.is_some() && glyph.transform.is_some() {
                self.stream_needs_retained = true;
                return Ok(());
            }
            let ((ix, iy), bin, sub, raw_origin) = if bilinear {
                if axis_aligned {
                    let ox = sx * f64::from(glyph.x) + tx;
                    if glyph.y.to_bits() != last_gy.to_bits() {
                        cached_dev_y = sy * f64::from(glyph.y) + ty;
                        let (iy, fy) = split_bilinear_origin(cached_dev_y);
                        cached_int_y = iy;
                        cached_fy_sub = fy;
                        last_gy = glyph.y;
                    }
                    let (ix, fx) = split_bilinear_origin(ox);
                    (
                        (ix, cached_int_y),
                        0_u8,
                        [fx, cached_fy_sub],
                        (ox, cached_dev_y),
                    )
                } else {
                    let o = self.transform * Point::new(f64::from(glyph.x), f64::from(glyph.y));
                    let (ix, fx) = split_bilinear_origin(o.x);
                    let (iy, fy) = split_bilinear_origin(o.y);
                    ((ix, iy), 0_u8, [fx, fy], (o.x, o.y))
                }
            } else if axis_aligned {
                let qx = (sx4 * f64::from(glyph.x) + tx4).floor();
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_precision_loss,
                    clippy::cast_sign_loss,
                    reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                )]
                let (ix, fx_bin) = if qx.is_finite() && qx.abs() < 4.5e15 {
                    let qxi = qx as i64;
                    ((qxi >> 2) as f64, (qxi & 3) as u8)
                } else {
                    let ix = (qx * 0.25).floor();
                    let fx = (qx - ix * 4.0) as i64;
                    (ix, (fx & 3) as u8)
                };
                if glyph.y.to_bits() != last_gy.to_bits() {
                    let qy = (sy4 * f64::from(glyph.y) + ty4).floor();
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_precision_loss,
                        clippy::cast_sign_loss,
                        reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                    )]
                    if qy.is_finite() && qy.abs() < 4.5e15 {
                        let qyi = qy as i64;
                        cached_int_y = (qyi >> 2) as f64;
                        cached_fy_bin = (qyi & 3) as u8;
                    } else {
                        cached_int_y = (qy * 0.25).floor();
                        cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                    }
                    last_gy = glyph.y;
                }
                (
                    (ix, cached_int_y),
                    (fx_bin << 2) | cached_fy_bin,
                    [0.0, 0.0],
                    (0.0, 0.0),
                )
            } else {
                let o = self.transform * Point::new(f64::from(glyph.x), f64::from(glyph.y));
                let (int_pos, (fx, fy)) = glyph::quantize_position(o.x, o.y);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "quantized subpixel fractions are in {0.0, 0.25, 0.5, 0.75}"
                )]
                let bin = (((fx * 4.0) as u8) << 2) | ((fy * 4.0) as u8);
                (int_pos, bin, [0.0, 0.0], (0.0, 0.0))
            };
            if let Some([cmin_x, cmax_x, cmin_y, cmax_y]) = origin_cull
                && (ix < cmin_x || ix > cmax_x || iy < cmin_y || iy > cmax_y)
            {
                continue;
            }
            let (entry, pending) = if let Some(entry) = strike.and_then(|s| s.get(glyph.id, bin)) {
                (entry, None)
            } else {
                let fraction = (
                    FRAC_BINS[usize::from(bin >> 2)],
                    FRAC_BINS[usize::from(bin & 3)],
                );
                let key = base_key.at(glyph.id, fraction);
                if let Some(entry) = glyphs.atlas.get(&key) {
                    (entry, None)
                } else if let Some(&pending) = self.anchor_scratch.pending_glyphs.get(&key) {
                    (self.pending_glyph_entry(pending), Some(pending))
                } else {
                    self.run_misses |= 2;
                    if let Some((tail, tstack)) = stream_tail {
                        self.prepare_stream_glyphs_from(tail, idx, tstack, glyphs)?;
                        if self.stream_needs_retained {
                            return Ok(());
                        }
                    } else {
                        self.prepare_run_glyphs(run, font, base_key, idx, origin_cull, glyphs)?;
                    }
                    let pending = self.anchor_scratch.pending_glyphs[&key];
                    (self.pending_glyph_entry(pending), Some(pending))
                }
            };
            if entry.w == 0 || entry.h == 0 {
                continue;
            }
            if !inst_ready {
                let data = self.resolved_paint(paint);
                self.apply_paint(&mut inst, &data);
                self.set_variant(&inst);
                self.record_instance_kind(&inst);
                inst_ready = true;
            }
            let (bounds, sub) = if scaled {
                scaled_bilinear_quad(raw_origin.0, raw_origin.1, entry, quad_scale)
            } else {
                let x0 = f32_f64(ix + f64::from(entry.left));
                let y0 = f32_f64(iy + f64::from(entry.top));
                let x1 = x0 + f32::from(entry.w) + f32::from(u8::from(sub[0] > 0.0));
                let y1 = y0 + f32::from(entry.h) + f32::from(u8::from(sub[1] > 0.0));
                ([x0, y0, x1, y1], sub)
            };
            min_x = min_x.min(bounds[0]);
            min_y = min_y.min(bounds[1]);
            max_x = max_x.max(bounds[2]);
            max_y = max_y.max(bounds[3]);
            inst.bounds = bounds;
            inst.shape.half = sub;
            inst.uv[0] = f32::from(entry.x);
            inst.uv[1] = f32::from(entry.y);
            let inst_idx = instance_index(self.frame.instances.len());
            self.frame.instances.push(inst);
            if let Some(pending) = pending {
                let patch = (inst_idx, pending, 0);
                self.emission_patches.push(patch);
                self.cell_patches.push(patch);
            }
        }
        if inst_ready && self.clip.is_none() {
            self.command_bounds = [min_x, min_y, max_x, max_y];
        }
        let emitted = self.frame.instances.len() - first;
        if emitted > 0
            && axis_aligned
            && !scaled
            && (!bilinear || (self.width < 65536.0 && self.height < 65536.0))
            && !font.has_colr
            && !font.has_bitmap
            && matches!(run.style, cherenkov::GlyphStyle::Fill)
            && self.clip.is_none()
            && self.mask_pending.is_none()
            && matches!(paint, ResolvedPaint::Solid(_))
            && self
                .frame
                .open
                .as_ref()
                .is_some_and(|o| o.pipeline == PipelineKind::SrcOver)
        {
            self.frame.compact_glyph_candidates += emitted;
        }
        if let Some(pending) = self.mask_pending
            && emitted > 0
        {
            self.mask_patches
                .extend((first..self.frame.instances.len()).map(|i| (instance_index(i), pending)));
        }
        Ok(())
    }

    /// Compact 32-byte solid non-bilinear glyph emission directly into
    /// `self.frame.compact_glyphs` for single-pass pure-glyph frames.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::suboptimal_flops,
        reason = "inlined axis-aligned subpixel quantization and 32-byte NEON glyph emission without libm fma"
    )]
    fn glyph_run_compact(
        &mut self,
        run: &GlyphRun,
        color: [f32; 4],
        font: &FontData,
        base_key: glyph::GlyphKey,
        strike: Option<&glyph::StrikeCache>,
        origin_cull: Option<[f64; 4]>,
        glyphs: &GlyphContext<'_>,
        stream_tail: Option<(&[cherenkov::Command], &[Affine])>,
    ) -> Result<(), RenderError> {
        const FRAC_BINS: [f32; 4] = [0.0, 0.25, 0.5, 0.75];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let first = self.frame.compact_glyphs.len();
        check_instance_bound(first + run.glyphs.len());
        self.frame.compact_glyphs.reserve(run.glyphs.len());
        let [sx, _, _, sy, tx, ty] = self.transform.as_coeffs();
        let sx4 = sx * 4.0;
        let tx4 = tx * 4.0 + 0.5;
        let sy4 = sy * 4.0;
        let ty4 = ty * 4.0 + 0.5;
        let mut last_gy = f32::NAN;
        let mut cached_int_y = 0.0_f64;
        let mut cached_fy_bin = 0_u8;
        let mut start_idx = 0_usize;
        let mut any_emitted = false;
        let want_first = self.frame.compact_glyphs.is_capturing_first();

        if let Some(strike) = strike {
            let dst_ptr = self.frame.compact_glyphs.spare_ptr();
            let mut out_n = 0_usize;
            let mut first_sig: Option<std::num::NonZeroU64> = None;
            if let Some([cx0, cx1, cy0, cy1]) = origin_cull.map(|[cx0, cx1, cy0, cy1]| {
                [
                    cx0 * 4.0 + 0.5,
                    cx1 * 4.0 + 0.5,
                    cy0 * 4.0 + 0.5,
                    cy1 * 4.0 + 0.5,
                ]
            }) {
                let mut cached_qy_raw = 0.0_f64;
                for (idx, glyph) in run.glyphs.iter().enumerate() {
                    if stream_tail.is_some() && glyph.transform.is_some() {
                        self.stream_needs_retained = true;
                        return Ok(());
                    }
                    let qx_raw = sx4 * f64::from(glyph.x) + tx4;
                    if glyph.y.to_bits() != last_gy.to_bits() {
                        cached_qy_raw = sy4 * f64::from(glyph.y) + ty4;
                        let qy = cached_qy_raw.floor();
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            clippy::cast_sign_loss,
                            reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                        )]
                        if qy.abs() < 4.5e15 {
                            let qyi = qy as i64;
                            cached_int_y = (qyi >> 2) as f64;
                            cached_fy_bin = (qyi & 3) as u8;
                        } else {
                            cached_int_y = (qy * 0.25).floor();
                            cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                        }
                        last_gy = glyph.y;
                    }
                    if qx_raw < cx0 || qx_raw > cx1 || cached_qy_raw < cy0 || cached_qy_raw > cy1 {
                        start_idx = idx + 1;
                        continue;
                    }
                    let qx = qx_raw.floor();
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_precision_loss,
                        clippy::cast_sign_loss,
                        reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                    )]
                    let (ix, fx_bin) = if qx.abs() < 4.5e15 {
                        let qxi = qx as i64;
                        ((qxi >> 2) as f64, (qxi & 3) as u8)
                    } else {
                        let ix = (qx * 0.25).floor();
                        (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
                    };
                    let bin = (fx_bin << 2) | cached_fy_bin;
                    let Some(entry) = strike.get(glyph.id, bin).or_else(|| {
                        Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, bin)
                    }) else {
                        start_idx = idx;
                        break;
                    };
                    start_idx = idx + 1;
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let x0 = f32_f64(ix + f64::from(entry.left));
                    let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                    let x1 = x0 + f32::from(entry.w);
                    let y1 = y0 + f32::from(entry.h);
                    min_x = min_x.min(x0);
                    min_y = min_y.min(y0);
                    max_x = max_x.max(x1);
                    max_y = max_y.max(y1);
                    if want_first && out_n == 0 {
                        first_sig = Some(super::damage::compact_glyph_signature(
                            [x0, y0, x1, y1],
                            [0.0, 0.0],
                            color,
                            entry.x,
                            entry.y,
                        ));
                    }
                    let rec = CompactGlyph {
                        pos: [x0, y0],
                        atlas_xy: u32::from(entry.x) | (u32::from(entry.y) << 16),
                        atlas_wh: u32::from(entry.w) | (u32::from(entry.h) << 16),
                        color,
                    };
                    // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                    unsafe {
                        dst_ptr.add(out_n).write(rec);
                    }
                    out_n += 1;
                }
            } else {
                #[cfg(target_arch = "aarch64")]
                let mut idx = 0_usize;
                #[cfg(target_arch = "aarch64")]
                {
                    use std::arch::aarch64::{
                        vaddq_f64, vcvtq_s64_f64, vdupq_n_f64, vgetq_lane_f64, vgetq_lane_s64,
                        vld1q_f32, vld1q_f64, vmulq_f64, vrndmq_f64, vst1q_f32,
                    };
                    let mut cached_iy_i64 = 0_i64;
                    let mut cached_iy_fast = false;
                    if let Some(first_g) = run.glyphs.first() {
                        let qy = (sy4 * f64::from(first_g.y) + ty4).floor();
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            clippy::cast_sign_loss,
                            reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                        )]
                        if qy.abs() < 4.5e15 {
                            let qyi = qy as i64;
                            cached_iy_i64 = qyi >> 2;
                            cached_int_y = cached_iy_i64 as f64;
                            cached_fy_bin = (qyi & 3) as u8;
                            cached_iy_fast = true;
                        } else {
                            cached_int_y = (qy * 0.25).floor();
                            cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                        }
                        last_gy = first_g.y;
                    }
                    let last_gy_bits = last_gy.to_bits();
                    if cached_iy_fast && run.glyphs.len() >= 2 {
                        const {
                            assert!(std::mem::size_of::<CompactGlyph>() == 32);
                            assert!(std::mem::offset_of!(CompactGlyph, pos) == 0);
                            assert!(std::mem::offset_of!(CompactGlyph, atlas_xy) == 8);
                            assert!(std::mem::offset_of!(CompactGlyph, atlas_wh) == 12);
                            assert!(std::mem::offset_of!(CompactGlyph, color) == 16);
                        }
                        // SAFETY: `aarch64` NEON is always available and `CompactGlyph` is 2 × 16 bytes.
                        unsafe {
                            let v_color = vld1q_f32(color.as_ptr());
                            let sx4_v = vdupq_n_f64(sx4);
                            let tx4_v = vdupq_n_f64(tx4);
                            let mut left_min = i64::MAX;
                            let mut top_min = i64::MAX;
                            let mut right_max = i64::MIN;
                            let mut bottom_max = i64::MIN;
                            while idx + 1 < run.glyphs.len() {
                                let g0 = &run.glyphs[idx];
                                let g1 = &run.glyphs[idx + 1];
                                if stream_tail.is_some()
                                    && (g0.transform.is_some() || g1.transform.is_some())
                                {
                                    self.stream_needs_retained = true;
                                    return Ok(());
                                }
                                if g0.y.to_bits() != last_gy_bits || g1.y.to_bits() != last_gy_bits
                                {
                                    break;
                                }
                                let gx = [f64::from(g0.x), f64::from(g1.x)];
                                let qx_v = vrndmq_f64(vaddq_f64(
                                    vmulq_f64(sx4_v, vld1q_f64(gx.as_ptr())),
                                    tx4_v,
                                ));
                                let qx0 = vgetq_lane_f64::<0>(qx_v);
                                let qx1 = vgetq_lane_f64::<1>(qx_v);
                                if !(qx0.abs() < 4.5e15 && qx1.abs() < 4.5e15) {
                                    break;
                                }
                                let int_v = vcvtq_s64_f64(qx_v);
                                let ix_q0 = vgetq_lane_s64::<0>(int_v);
                                let ix_q1 = vgetq_lane_s64::<1>(int_v);
                                #[expect(clippy::cast_sign_loss, reason = "(& 3) is 0..=3")]
                                let bin0 = (((ix_q0 & 3) as u8) << 2) | cached_fy_bin;
                                #[expect(clippy::cast_sign_loss, reason = "(& 3) is 0..=3")]
                                let bin1 = (((ix_q1 & 3) as u8) << 2) | cached_fy_bin;
                                let e0 = strike.get(g0.id, bin0).or_else(|| {
                                    Self::strike_atlas_fallback(
                                        glyphs.atlas,
                                        &base_key,
                                        g0.id,
                                        bin0,
                                    )
                                });
                                let e1 = strike.get(g1.id, bin1).or_else(|| {
                                    Self::strike_atlas_fallback(
                                        glyphs.atlas,
                                        &base_key,
                                        g1.id,
                                        bin1,
                                    )
                                });
                                let (Some(e0), Some(e1)) = (e0, e1) else {
                                    break;
                                };
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "pixel glyph coordinates fit exact f32 integer range"
                                )]
                                if e0.w != 0 && e0.h != 0 {
                                    let x0_i = (ix_q0 >> 2) + i64::from(e0.left);
                                    let y0_i = cached_iy_i64 + i64::from(e0.top);
                                    let x1_i = x0_i + i64::from(e0.w);
                                    let y1_i = y0_i + i64::from(e0.h);
                                    left_min = left_min.min(x0_i);
                                    top_min = top_min.min(y0_i);
                                    right_max = right_max.max(x1_i);
                                    bottom_max = bottom_max.max(y1_i);
                                    let x0 = x0_i as f32;
                                    let y0 = y0_i as f32;
                                    if want_first && out_n == 0 {
                                        first_sig = Some(super::damage::compact_glyph_signature(
                                            [x0, y0, x1_i as f32, y1_i as f32],
                                            [0.0, 0.0],
                                            color,
                                            e0.x,
                                            e0.y,
                                        ));
                                    }
                                    let xy = u32::from(e0.x) | (u32::from(e0.y) << 16);
                                    let wh = u32::from(e0.w) | (u32::from(e0.h) << 16);
                                    let hdr = [x0, y0, f32::from_bits(xy), f32::from_bits(wh)];
                                    let dst = dst_ptr.add(out_n).cast::<f32>();
                                    vst1q_f32(dst, vld1q_f32(hdr.as_ptr()));
                                    vst1q_f32(dst.add(4), v_color);
                                    out_n += 1;
                                }
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "pixel glyph coordinates fit exact f32 integer range"
                                )]
                                if e1.w != 0 && e1.h != 0 {
                                    let x0_i = (ix_q1 >> 2) + i64::from(e1.left);
                                    let y0_i = cached_iy_i64 + i64::from(e1.top);
                                    let x1_i = x0_i + i64::from(e1.w);
                                    let y1_i = y0_i + i64::from(e1.h);
                                    left_min = left_min.min(x0_i);
                                    top_min = top_min.min(y0_i);
                                    right_max = right_max.max(x1_i);
                                    bottom_max = bottom_max.max(y1_i);
                                    let x0 = x0_i as f32;
                                    let y0 = y0_i as f32;
                                    if want_first && out_n == 0 {
                                        first_sig = Some(super::damage::compact_glyph_signature(
                                            [x0, y0, x1_i as f32, y1_i as f32],
                                            [0.0, 0.0],
                                            color,
                                            e1.x,
                                            e1.y,
                                        ));
                                    }
                                    let xy = u32::from(e1.x) | (u32::from(e1.y) << 16);
                                    let wh = u32::from(e1.w) | (u32::from(e1.h) << 16);
                                    let hdr = [x0, y0, f32::from_bits(xy), f32::from_bits(wh)];
                                    let dst = dst_ptr.add(out_n).cast::<f32>();
                                    vst1q_f32(dst, vld1q_f32(hdr.as_ptr()));
                                    vst1q_f32(dst.add(4), v_color);
                                    out_n += 1;
                                }
                                idx += 2;
                                start_idx = idx;
                            }
                            #[expect(
                                clippy::cast_precision_loss,
                                reason = "pixel glyph bounds fit exact f32 integer range"
                            )]
                            if left_min <= right_max {
                                min_x = min_x.min(left_min as f32);
                                min_y = min_y.min(top_min as f32);
                                max_x = max_x.max(right_max as f32);
                                max_y = max_y.max(bottom_max as f32);
                            }
                        }
                    }
                }
                #[cfg(not(target_arch = "aarch64"))]
                let idx = 0_usize;
                for (idx, glyph) in run.glyphs.iter().enumerate().skip(idx) {
                    if stream_tail.is_some() && glyph.transform.is_some() {
                        self.stream_needs_retained = true;
                        return Ok(());
                    }
                    let qx = (sx4 * f64::from(glyph.x) + tx4).floor();
                    if glyph.y.to_bits() != last_gy.to_bits() {
                        let qy = (sy4 * f64::from(glyph.y) + ty4).floor();
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_precision_loss,
                            clippy::cast_sign_loss,
                            reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                        )]
                        if qy.abs() < 4.5e15 {
                            let qyi = qy as i64;
                            cached_int_y = (qyi >> 2) as f64;
                            cached_fy_bin = (qyi & 3) as u8;
                        } else {
                            cached_int_y = (qy * 0.25).floor();
                            cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                        }
                        last_gy = glyph.y;
                    }
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_precision_loss,
                        clippy::cast_sign_loss,
                        reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                    )]
                    let (ix, fx_bin) = if qx.abs() < 4.5e15 {
                        let qxi = qx as i64;
                        ((qxi >> 2) as f64, (qxi & 3) as u8)
                    } else {
                        let ix = (qx * 0.25).floor();
                        (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
                    };
                    let bin = (fx_bin << 2) | cached_fy_bin;
                    let Some(entry) = strike.get(glyph.id, bin).or_else(|| {
                        Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, bin)
                    }) else {
                        start_idx = idx;
                        break;
                    };
                    start_idx = idx + 1;
                    if entry.w == 0 || entry.h == 0 {
                        continue;
                    }
                    let x0 = f32_f64(ix + f64::from(entry.left));
                    let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                    let x1 = x0 + f32::from(entry.w);
                    let y1 = y0 + f32::from(entry.h);
                    min_x = min_x.min(x0);
                    min_y = min_y.min(y0);
                    max_x = max_x.max(x1);
                    max_y = max_y.max(y1);
                    if want_first && out_n == 0 {
                        first_sig = Some(super::damage::compact_glyph_signature(
                            [x0, y0, x1, y1],
                            [0.0, 0.0],
                            color,
                            entry.x,
                            entry.y,
                        ));
                    }
                    let rec = CompactGlyph {
                        pos: [x0, y0],
                        atlas_xy: u32::from(entry.x) | (u32::from(entry.y) << 16),
                        atlas_wh: u32::from(entry.w) | (u32::from(entry.h) << 16),
                        color,
                    };
                    // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                    unsafe {
                        dst_ptr.add(out_n).write(rec);
                    }
                    out_n += 1;
                }
            }
            if out_n > 0 {
                // SAFETY: `dst_ptr[..out_n]` was initialized in-bounds after `reserve`.
                unsafe {
                    self.frame.compact_glyphs.set_len(first + out_n);
                }
                if let Some(sig) = first_sig {
                    self.frame.compact_glyphs.record_first_sig_if_armed(sig);
                }
                any_emitted = true;
            }
            if start_idx == run.glyphs.len() {
                if any_emitted {
                    self.command_bounds = [min_x, min_y, max_x, max_y];
                }
                return Ok(());
            }
        }

        for (idx, glyph) in run.glyphs.iter().enumerate().skip(start_idx) {
            if stream_tail.is_some() && glyph.transform.is_some() {
                self.stream_needs_retained = true;
                return Ok(());
            }
            let qx = (sx4 * f64::from(glyph.x) + tx4).floor();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_precision_loss,
                clippy::cast_sign_loss,
                reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
            )]
            let (ix, fx_bin) = if qx.is_finite() && qx.abs() < 4.5e15 {
                let qxi = qx as i64;
                ((qxi >> 2) as f64, (qxi & 3) as u8)
            } else {
                let ix = (qx * 0.25).floor();
                (ix, ((qx - ix * 4.0) as i64 & 3) as u8)
            };
            if glyph.y.to_bits() != last_gy.to_bits() {
                let qy = (sy4 * f64::from(glyph.y) + ty4).floor();
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_precision_loss,
                    clippy::cast_sign_loss,
                    reason = "pixel glyph coordinates fit i64/f64 exact integer range and (& 3) is 0..=3"
                )]
                if qy.is_finite() && qy.abs() < 4.5e15 {
                    let qyi = qy as i64;
                    cached_int_y = (qyi >> 2) as f64;
                    cached_fy_bin = (qyi & 3) as u8;
                } else {
                    cached_int_y = (qy * 0.25).floor();
                    cached_fy_bin = ((qy - cached_int_y * 4.0) as i64 & 3) as u8;
                }
                last_gy = glyph.y;
            }
            let iy = cached_int_y;
            if let Some([cmin_x, cmax_x, cmin_y, cmax_y]) = origin_cull
                && (ix < cmin_x || ix > cmax_x || iy < cmin_y || iy > cmax_y)
            {
                continue;
            }
            let bin = (fx_bin << 2) | cached_fy_bin;
            let (entry, pending) = if let Some(entry) = strike.and_then(|s| s.get(glyph.id, bin)) {
                (entry, None)
            } else {
                let fraction = (
                    FRAC_BINS[usize::from(bin >> 2)],
                    FRAC_BINS[usize::from(bin & 3)],
                );
                let key = base_key.at(glyph.id, fraction);
                if let Some(entry) = glyphs.atlas.get(&key) {
                    (entry, None)
                } else if let Some(&pending) = self.anchor_scratch.pending_glyphs.get(&key) {
                    (self.pending_glyph_entry(pending), Some(pending))
                } else {
                    self.run_misses |= 2;
                    if let Some((tail, tstack)) = stream_tail {
                        self.prepare_stream_glyphs_from(tail, idx, tstack, glyphs)?;
                        if self.stream_needs_retained {
                            return Ok(());
                        }
                    } else {
                        self.prepare_run_glyphs(run, font, base_key, idx, origin_cull, glyphs)?;
                    }
                    let pending = self.anchor_scratch.pending_glyphs[&key];
                    (self.pending_glyph_entry(pending), Some(pending))
                }
            };
            if entry.w == 0 || entry.h == 0 {
                continue;
            }
            let x0 = f32_f64(ix + f64::from(entry.left));
            let y0 = f32_f64(iy + f64::from(entry.top));
            let x1 = x0 + f32::from(entry.w);
            let y1 = y0 + f32::from(entry.h);
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
            if !any_emitted && self.frame.compact_glyphs.is_capturing_first() {
                self.frame.compact_glyphs.record_first_sig_if_armed(
                    super::damage::compact_glyph_signature(
                        [x0, y0, x1, y1],
                        [0.0, 0.0],
                        color,
                        entry.x,
                        entry.y,
                    ),
                );
            }
            let glyph_idx = instance_index(self.frame.compact_glyphs.len());
            self.frame.compact_glyphs.push(CompactGlyph {
                pos: [x0, y0],
                atlas_xy: u32::from(entry.x) | (u32::from(entry.y) << 16),
                atlas_wh: u32::from(entry.w) | (u32::from(entry.h) << 16),
                color,
            });
            any_emitted = true;
            if let Some(pending) = pending {
                let patch = (glyph_idx, pending, 0);
                self.emission_patches.push(patch);
                self.cell_patches.push(patch);
            }
        }
        if any_emitted {
            self.command_bounds = [min_x, min_y, max_x, max_y];
        }
        Ok(())
    }

    /// Compact 32-byte solid unscaled bilinear glyph emission directly into
    /// `self.frame.compact_glyphs`, packing the 1/256-quantized fractional
    /// subpixel shift into `CompactGlyph::pos` (`[x0 + fx, y0 + fy]`).
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::suboptimal_flops,
        reason = "inlined axis-aligned bilinear subpixel emission into 32-byte CompactGlyph slots without libm fma"
    )]
    fn glyph_run_compact_bilinear(
        &mut self,
        run: &GlyphRun,
        color: [f32; 4],
        font: &FontData,
        base_key: glyph::GlyphKey,
        strike: Option<&glyph::StrikeCache>,
        origin_cull: Option<[f64; 4]>,
        glyphs: &GlyphContext<'_>,
        stream_tail: Option<(&[cherenkov::Command], &[Affine])>,
    ) -> Result<(), RenderError> {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let first = self.frame.compact_glyphs.len();
        check_instance_bound(first + run.glyphs.len());
        self.frame.compact_glyphs.reserve(run.glyphs.len());
        let [sx, _, _, sy, tx, ty] = self.transform.as_coeffs();
        let mut last_gy = f32::NAN;
        let mut cached_dev_y = 0.0_f64;
        let mut cached_int_y = 0.0_f64;
        let mut cached_fy_sub = 0.0_f32;
        let mut cached_fy_pad = 0.0_f32;
        let mut start_idx = 0_usize;
        let mut any_emitted = false;
        let want_first = self.frame.compact_glyphs.is_capturing_first();

        if let Some(strike) = strike {
            let dst_ptr = self.frame.compact_glyphs.spare_ptr();
            let mut out_n = 0_usize;
            let mut first_sig: Option<std::num::NonZeroU64> = None;
            #[cfg(target_arch = "aarch64")]
            let mut idx = 0_usize;
            #[cfg(target_arch = "aarch64")]
            if origin_cull.is_none() {
                use std::arch::aarch64::{
                    vaddq_f64, vcvtq_s64_f64, vdupq_n_f64, vgetq_lane_f64, vgetq_lane_s64,
                    vld1q_f32, vld1q_f64, vmulq_f64, vrndmq_f64, vst1q_f32,
                };
                let mut cached_iy_i64 = 0_i64;
                let mut cached_fy_pad_i64 = 0_i64;
                let mut cached_iy_fast = false;
                if let Some(first_g) = run.glyphs.first() {
                    cached_dev_y = sy * f64::from(first_g.y) + ty;
                    let qy = (cached_dev_y * 256.0 + 0.5).floor();
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_precision_loss,
                        clippy::cast_sign_loss,
                        reason = "pixel glyph coordinates fit exact i64/f64 range and (& 255) is 0..=255"
                    )]
                    if qy.is_finite() && qy.abs() < 4.5e15 {
                        let qyi = qy as i64;
                        cached_iy_i64 = qyi >> 8;
                        cached_int_y = cached_iy_i64 as f64;
                        let fy_u8 = (qyi & 255) as u8;
                        cached_fy_sub = f32::from(fy_u8) * (1.0 / 256.0);
                        cached_fy_pad = f32::from(u8::from(fy_u8 != 0));
                        cached_fy_pad_i64 = i64::from(fy_u8 != 0);
                        cached_iy_fast = true;
                    } else {
                        let (iy, fy) = split_bilinear_origin(cached_dev_y);
                        cached_int_y = iy;
                        cached_fy_sub = fy;
                        cached_fy_pad = f32::from(u8::from(fy > 0.0));
                    }
                    last_gy = first_g.y;
                }
                let last_gy_bits = last_gy.to_bits();
                if cached_iy_fast && run.glyphs.len() >= 2 {
                    const {
                        assert!(std::mem::size_of::<CompactGlyph>() == 32);
                        assert!(std::mem::offset_of!(CompactGlyph, pos) == 0);
                        assert!(std::mem::offset_of!(CompactGlyph, atlas_xy) == 8);
                        assert!(std::mem::offset_of!(CompactGlyph, atlas_wh) == 12);
                        assert!(std::mem::offset_of!(CompactGlyph, color) == 16);
                    }
                    // SAFETY: `aarch64` NEON is always available and `CompactGlyph` is 2 × 16 bytes.
                    unsafe {
                        let v_color = vld1q_f32(color.as_ptr());
                        let sx_v = vdupq_n_f64(sx);
                        let tx_v = vdupq_n_f64(tx);
                        let scale256_v = vdupq_n_f64(256.0);
                        let half_v = vdupq_n_f64(0.5);
                        let mut left_min = i64::MAX;
                        let mut top_min = i64::MAX;
                        let mut right_max = i64::MIN;
                        let mut bottom_max = i64::MIN;
                        while idx + 1 < run.glyphs.len() {
                            let g0 = &run.glyphs[idx];
                            let g1 = &run.glyphs[idx + 1];
                            if stream_tail.is_some()
                                && (g0.transform.is_some() || g1.transform.is_some())
                            {
                                self.stream_needs_retained = true;
                                return Ok(());
                            }
                            if g0.y.to_bits() != last_gy_bits || g1.y.to_bits() != last_gy_bits {
                                break;
                            }
                            let gx = [f64::from(g0.x), f64::from(g1.x)];
                            let ox_v = vaddq_f64(vmulq_f64(sx_v, vld1q_f64(gx.as_ptr())), tx_v);
                            let qx_v = vrndmq_f64(vaddq_f64(vmulq_f64(ox_v, scale256_v), half_v));
                            let qx0 = vgetq_lane_f64::<0>(qx_v);
                            let qx1 = vgetq_lane_f64::<1>(qx_v);
                            if !(qx0.abs() < 4.5e15 && qx1.abs() < 4.5e15) {
                                break;
                            }
                            let int_v = vcvtq_s64_f64(qx_v);
                            let iq0 = vgetq_lane_s64::<0>(int_v);
                            let iq1 = vgetq_lane_s64::<1>(int_v);
                            let e0 = strike.get(g0.id, 0).or_else(|| {
                                Self::strike_atlas_fallback(glyphs.atlas, &base_key, g0.id, 0)
                            });
                            let e1 = strike.get(g1.id, 0).or_else(|| {
                                Self::strike_atlas_fallback(glyphs.atlas, &base_key, g1.id, 0)
                            });
                            let (Some(e0), Some(e1)) = (e0, e1) else {
                                break;
                            };
                            #[expect(
                                clippy::cast_precision_loss,
                                clippy::cast_sign_loss,
                                reason = "(& 255) is 0..=255 and pixel glyph coordinates fit exact f32 integer range"
                            )]
                            if e0.w != 0 && e0.h != 0 {
                                let fx0_u8 = (iq0 & 255) as u8;
                                let fx0 = f32::from(fx0_u8) * (1.0 / 256.0);
                                let x0_i = (iq0 >> 8) + i64::from(e0.left);
                                let y0_i = cached_iy_i64 + i64::from(e0.top);
                                let x1_i = x0_i + i64::from(e0.w) + i64::from(fx0_u8 != 0);
                                let y1_i = y0_i + i64::from(e0.h) + cached_fy_pad_i64;
                                left_min = left_min.min(x0_i);
                                top_min = top_min.min(y0_i);
                                right_max = right_max.max(x1_i);
                                bottom_max = bottom_max.max(y1_i);
                                let x0 = x0_i as f32;
                                let y0 = y0_i as f32;
                                if want_first && out_n == 0 {
                                    first_sig = Some(super::damage::compact_glyph_signature(
                                        [x0, y0, x1_i as f32, y1_i as f32],
                                        [fx0, cached_fy_sub],
                                        color,
                                        e0.x,
                                        e0.y,
                                    ));
                                }
                                let xy = u32::from(e0.x) | (u32::from(e0.y) << 16);
                                let wh = u32::from(e0.w) | (u32::from(e0.h) << 16);
                                let hdr = [
                                    x0 + fx0,
                                    y0 + cached_fy_sub,
                                    f32::from_bits(xy),
                                    f32::from_bits(wh),
                                ];
                                let dst = dst_ptr.add(out_n).cast::<f32>();
                                vst1q_f32(dst, vld1q_f32(hdr.as_ptr()));
                                vst1q_f32(dst.add(4), v_color);
                                out_n += 1;
                            }
                            #[expect(
                                clippy::cast_precision_loss,
                                clippy::cast_sign_loss,
                                reason = "(& 255) is 0..=255 and pixel glyph coordinates fit exact f32 integer range"
                            )]
                            if e1.w != 0 && e1.h != 0 {
                                let fx1_u8 = (iq1 & 255) as u8;
                                let fx1 = f32::from(fx1_u8) * (1.0 / 256.0);
                                let x0_i = (iq1 >> 8) + i64::from(e1.left);
                                let y0_i = cached_iy_i64 + i64::from(e1.top);
                                let x1_i = x0_i + i64::from(e1.w) + i64::from(fx1_u8 != 0);
                                let y1_i = y0_i + i64::from(e1.h) + cached_fy_pad_i64;
                                left_min = left_min.min(x0_i);
                                top_min = top_min.min(y0_i);
                                right_max = right_max.max(x1_i);
                                bottom_max = bottom_max.max(y1_i);
                                let x0 = x0_i as f32;
                                let y0 = y0_i as f32;
                                if want_first && out_n == 0 {
                                    first_sig = Some(super::damage::compact_glyph_signature(
                                        [x0, y0, x1_i as f32, y1_i as f32],
                                        [fx1, cached_fy_sub],
                                        color,
                                        e1.x,
                                        e1.y,
                                    ));
                                }
                                let xy = u32::from(e1.x) | (u32::from(e1.y) << 16);
                                let wh = u32::from(e1.w) | (u32::from(e1.h) << 16);
                                let hdr = [
                                    x0 + fx1,
                                    y0 + cached_fy_sub,
                                    f32::from_bits(xy),
                                    f32::from_bits(wh),
                                ];
                                let dst = dst_ptr.add(out_n).cast::<f32>();
                                vst1q_f32(dst, vld1q_f32(hdr.as_ptr()));
                                vst1q_f32(dst.add(4), v_color);
                                out_n += 1;
                            }
                            idx += 2;
                            start_idx = idx;
                        }
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "pixel glyph bounds fit exact f32 integer range"
                        )]
                        if left_min <= right_max {
                            min_x = min_x.min(left_min as f32);
                            min_y = min_y.min(top_min as f32);
                            max_x = max_x.max(right_max as f32);
                            max_y = max_y.max(bottom_max as f32);
                        }
                    }
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            let idx = 0_usize;
            for (idx, glyph) in run.glyphs.iter().enumerate().skip(idx) {
                if stream_tail.is_some() && glyph.transform.is_some() {
                    self.stream_needs_retained = true;
                    return Ok(());
                }
                let ox = sx * f64::from(glyph.x) + tx;
                if glyph.y.to_bits() != last_gy.to_bits() {
                    cached_dev_y = sy * f64::from(glyph.y) + ty;
                    let (iy, fy) = split_bilinear_origin(cached_dev_y);
                    cached_int_y = iy;
                    cached_fy_sub = fy;
                    cached_fy_pad = f32::from(u8::from(fy > 0.0));
                    last_gy = glyph.y;
                }
                if let Some([cx0, cx1, cy0, cy1]) = origin_cull
                    && (ox < cx0 || ox > cx1 || cached_dev_y < cy0 || cached_dev_y > cy1)
                {
                    start_idx = idx + 1;
                    continue;
                }
                let Some(entry) = strike
                    .get(glyph.id, 0)
                    .or_else(|| Self::strike_atlas_fallback(glyphs.atlas, &base_key, glyph.id, 0))
                else {
                    start_idx = idx;
                    break;
                };
                start_idx = idx + 1;
                if entry.w == 0 || entry.h == 0 {
                    continue;
                }
                let (ix, fx) = split_bilinear_origin(ox);
                let x0 = f32_f64(ix + f64::from(entry.left));
                let y0 = f32_f64(cached_int_y + f64::from(entry.top));
                let x1 = x0 + f32::from(entry.w) + f32::from(u8::from(fx > 0.0));
                let y1 = y0 + f32::from(entry.h) + cached_fy_pad;
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x1);
                max_y = max_y.max(y1);
                if want_first && out_n == 0 {
                    first_sig = Some(super::damage::compact_glyph_signature(
                        [x0, y0, x1, y1],
                        [fx, cached_fy_sub],
                        color,
                        entry.x,
                        entry.y,
                    ));
                }
                let rec = CompactGlyph {
                    pos: [x0 + fx, y0 + cached_fy_sub],
                    atlas_xy: u32::from(entry.x) | (u32::from(entry.y) << 16),
                    atlas_wh: u32::from(entry.w) | (u32::from(entry.h) << 16),
                    color,
                };
                // SAFETY: `reserve(run.glyphs.len())` guaranteed `out_n < spare capacity`.
                unsafe {
                    dst_ptr.add(out_n).write(rec);
                }
                out_n += 1;
            }
            if out_n > 0 {
                // SAFETY: `dst_ptr[..out_n]` was initialized in-bounds after `reserve`.
                unsafe {
                    self.frame.compact_glyphs.set_len(first + out_n);
                }
                if let Some(sig) = first_sig {
                    self.frame.compact_glyphs.record_first_sig_if_armed(sig);
                }
                any_emitted = true;
            }
            if start_idx == run.glyphs.len() {
                if any_emitted {
                    self.command_bounds = [min_x, min_y, max_x, max_y];
                }
                return Ok(());
            }
        }

        for (idx, glyph) in run.glyphs.iter().enumerate().skip(start_idx) {
            if stream_tail.is_some() && glyph.transform.is_some() {
                self.stream_needs_retained = true;
                return Ok(());
            }
            let ox = sx * f64::from(glyph.x) + tx;
            if glyph.y.to_bits() != last_gy.to_bits() {
                cached_dev_y = sy * f64::from(glyph.y) + ty;
                let (iy, fy) = split_bilinear_origin(cached_dev_y);
                cached_int_y = iy;
                cached_fy_sub = fy;
                last_gy = glyph.y;
            }
            let (ix, fx) = split_bilinear_origin(ox);
            let iy = cached_int_y;
            if let Some([cmin_x, cmax_x, cmin_y, cmax_y]) = origin_cull
                && (ix < cmin_x || ix > cmax_x || iy < cmin_y || iy > cmax_y)
            {
                continue;
            }
            let (entry, pending) = if let Some(entry) = strike.and_then(|s| s.get(glyph.id, 0)) {
                (entry, None)
            } else {
                let key = base_key.at(glyph.id, (0.0, 0.0));
                if let Some(entry) = glyphs.atlas.get(&key) {
                    (entry, None)
                } else if let Some(&pending) = self.anchor_scratch.pending_glyphs.get(&key) {
                    (self.pending_glyph_entry(pending), Some(pending))
                } else {
                    self.run_misses |= 2;
                    if let Some((tail, tstack)) = stream_tail {
                        self.prepare_stream_glyphs_from(tail, idx, tstack, glyphs)?;
                        if self.stream_needs_retained {
                            return Ok(());
                        }
                    } else {
                        self.prepare_run_glyphs(run, font, base_key, idx, origin_cull, glyphs)?;
                    }
                    let pending = self.anchor_scratch.pending_glyphs[&key];
                    (self.pending_glyph_entry(pending), Some(pending))
                }
            };
            if entry.w == 0 || entry.h == 0 {
                continue;
            }
            let x0 = f32_f64(ix + f64::from(entry.left));
            let y0 = f32_f64(iy + f64::from(entry.top));
            let x1 = x0 + f32::from(entry.w) + f32::from(u8::from(fx > 0.0));
            let y1 = y0 + f32::from(entry.h) + f32::from(u8::from(cached_fy_sub > 0.0));
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
            if !any_emitted && self.frame.compact_glyphs.is_capturing_first() {
                self.frame.compact_glyphs.record_first_sig_if_armed(
                    super::damage::compact_glyph_signature(
                        [x0, y0, x1, y1],
                        [fx, cached_fy_sub],
                        color,
                        entry.x,
                        entry.y,
                    ),
                );
            }
            let glyph_idx = instance_index(self.frame.compact_glyphs.len());
            self.frame.compact_glyphs.push(CompactGlyph {
                pos: [x0 + fx, y0 + cached_fy_sub],
                atlas_xy: u32::from(entry.x) | (u32::from(entry.y) << 16),
                atlas_wh: u32::from(entry.w) | (u32::from(entry.h) << 16),
                color,
            });
            any_emitted = true;
            if let Some(pending) = pending {
                let patch = (glyph_idx, pending, 0);
                self.emission_patches.push(patch);
                self.cell_patches.push(patch);
            }
        }
        if any_emitted {
            self.command_bounds = [min_x, min_y, max_x, max_y];
        }
        Ok(())
    }
}

/// Validates a member effect and returns its sampling reach in device
/// pixels — how far beyond the member bounds its samples can land.
/// Invalid parameters fail like other invalid input: an explicit
/// [`RenderError::Render`].
fn effect_reach(effect: &cherenkov::BackdropEffect) -> Result<f32, RenderError> {
    match effect {
        cherenkov::BackdropEffect::Color(matrix) => {
            if matrix.0.iter().all(|v| v.is_finite()) {
                Ok(0.0)
            } else {
                Err(RenderError::Render(
                    "backdrop colour effect has a non-finite matrix entry".into(),
                ))
            }
        }
        cherenkov::BackdropEffect::Refraction(r) => {
            if r.depth.is_finite() && r.depth > 0.0 && r.strength.is_finite() && r.strength >= 0.0 {
                Ok(r.strength)
            } else {
                Err(RenderError::Render(
                    "backdrop refraction needs depth > 0 and strength >= 0, finite".into(),
                ))
            }
        }
        cherenkov::BackdropEffect::Rim(r) => {
            if r.width.is_finite()
                && r.width > 0.0
                && r.gain.is_finite()
                && r.color.iter().all(|v| v.is_finite())
            {
                Ok(0.0)
            } else {
                Err(RenderError::Render(
                    "backdrop rim needs width > 0 and a finite colour and gain".into(),
                ))
            }
        }
        // `LevelRamp`'s constructor validates its parameters.
        cherenkov::BackdropEffect::Level(_) => Ok(0.0),
        cherenkov::BackdropEffect::Shader(s) => {
            if s.uniforms.len() <= 64
                && s.uniforms.iter().all(|v| v.is_finite())
                && effect.reach().is_finite()
            {
                Ok(effect.reach())
            } else {
                Err(RenderError::Render(
                    "backdrop shader effect needs at most 64 finite uniforms".into(),
                ))
            }
        }
    }
}

/// Pushes a union member's record into `stops` — exactly two `Stop`s:
/// `(clip_inv[0], clip_inv[1], shape_a, shape_b)` packed across the
/// `color`/`offset`/`pad` lanes — the member's own device-to-clip
/// inverse and centred shape the fragment reads back through
/// `union_member_dist`.
fn push_union_record(stops: &mut Vec<Stop>, record: DeviceClip) {
    let inv = affine(record.inv);
    stops.push(Stop {
        color: [inv[0], inv[1], inv[2], inv[3]],
        offset: inv[4],
        pad: [inv[5], inv[6], inv[7]],
    });
    stops.push(Stop {
        color: [
            record.shape.half[0],
            record.shape.half[1],
            record.shape.aspect,
            record.shape.exponent,
        ],
        offset: record.shape.radii[0],
        pad: [
            record.shape.radii[1],
            record.shape.radii[2],
            record.shape.radii[3],
        ],
    });
}

/// Inflates a backdrop plan's members for the union field and writes
/// the group's member records: a union-field member's draw bounds grow
/// by `r(n) + outer + 1.5px` and its aproned footprint by `reach + r(n) +
/// outer + 1.5px`, and the capture union rebuilds from the footprints. A
/// member with no union behind it and no `outer` extent is not
/// inflated. A union group's members then share one `[k, n, 0, 0]`-headed
/// run of clip records in `stops` (one header `Stop`, two per member);
/// a lone `outer` member of a non-union group draws against its own
/// field through a one-member run (`k = 0`).
fn plan_union(plan: &mut BackdropPlan, stops: &mut Vec<Stop>) -> Result<(), RenderError> {
    let union_spec = plan.spec.union_field();
    let union_k = union_spec.map(cherenkov::BackdropUnion::get);
    let n = plan.aproned.len();
    let has_outer = plan.members.values().any(|m| m.outer > 0.0);
    if union_spec.is_none() && !has_outer {
        return Ok(());
    }
    if union_spec.is_some() && n > cherenkov::BackdropUnion::MAX_MEMBERS as usize {
        return Err(RenderError::Unsupported(names::BACKDROP_UNION_MEMBERS));
    }
    let r = union_spec.map_or(0.0, |u| u.inflation(n));
    let mut union = Rect::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for (id, fp) in &mut plan.aproned {
        let entry = plan
            .members
            .get_mut(id)
            .expect("an aproned member is planned");
        // Union-field members inflate by `r(n) + outer + 1.5`; members
        // with no field behind them are not inflated at all.
        let pad = if union_spec.is_some() || entry.outer > 0.0 {
            r + f64::from(entry.outer) + 1.5
        } else {
            0.0
        };
        entry.draw = entry.bounds.inflate(pad, pad);
        *fp = entry
            .bounds
            .inflate(f64::from(entry.reach) + pad, f64::from(entry.reach) + pad);
        union = union.union(*fp);
    }
    plan.union = union;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "member runs stay below u32 and member counts below 2^24"
    )]
    if let Some(k) = union_k {
        let has_emission = plan
            .members
            .values()
            .any(|m| m.emission.into_iter().any(|v| v.abs() > 0.0));
        let base = stops.len() as u32;
        stops.push(Stop {
            color: [k, n as f32, f32::from(u8::from(has_emission)), 1.0],
            offset: 0.0,
            pad: [0.0; 3],
        });
        for (id, _) in &plan.aproned {
            let entry = plan
                .members
                .get_mut(id)
                .expect("an aproned member is planned");
            push_union_record(stops, entry.record.expect("union members carry records"));
            if has_emission {
                stops.push(Stop {
                    color: entry.emission,
                    offset: 0.0,
                    pad: [0.0; 3],
                });
            }
            entry.union = Some(base);
        }
    } else {
        // A lone `outer` member of a non-union group still draws
        // against its own field: a one-member record run, pushed in
        // paint order like the union branch above.
        for i in 0..plan.aproned.len() {
            let id = plan.aproned[i].0;
            let entry = plan
                .members
                .get_mut(&id)
                .expect("an aproned member is planned");
            if entry.outer > 0.0 {
                let base = stops.len() as u32;
                stops.push(Stop {
                    color: [0.0, 1.0, 0.0, 0.0],
                    offset: 0.0,
                    pad: [0.0; 3],
                });
                push_union_record(stops, entry.record.expect("outer members carry records"));
                entry.union = Some(base);
            }
        }
    }
    Ok(())
}

/// Pushes a member effect's parameters into `stops` and returns its
/// `(kind, stop count)`: `Color` packs three row stops (the row's
/// `[r, g, b, bias]` in `color`), `Refraction` one stop (`depth`,
/// `strength` in `color.xy`), `Rim` two stops (`(width, r, g, b)` and
/// `(a, gain)`), `Level` one stop (`(depth, edge, interior)`),
/// `Shader` the uniforms packed four per stop, zero-filled.
fn push_effect_stops(stops: &mut Vec<Stop>, effect: &cherenkov::BackdropEffect) -> (u32, u32) {
    use super::instance::{
        EFFECT_COLOR, EFFECT_LEVEL, EFFECT_REFRACTION, EFFECT_RIM, EFFECT_SHADER,
    };
    let push = |stops: &mut Vec<Stop>, v: [f32; 4]| {
        stops.push(Stop {
            color: v,
            offset: 0.0,
            pad: [0.0; 3],
        });
    };
    match effect {
        cherenkov::BackdropEffect::Color(matrix) => {
            for row in matrix.0.as_chunks::<4>().0 {
                push(stops, *row);
            }
            (EFFECT_COLOR, 3)
        }
        cherenkov::BackdropEffect::Refraction(r) => {
            push(stops, [r.depth, r.strength, 0.0, 0.0]);
            (EFFECT_REFRACTION, 1)
        }
        cherenkov::BackdropEffect::Rim(r) => {
            push(stops, [r.width, r.color[0], r.color[1], r.color[2]]);
            push(stops, [r.color[3], r.gain, 0.0, 0.0]);
            (EFFECT_RIM, 2)
        }
        cherenkov::BackdropEffect::Level(r) => {
            push(stops, [r.depth(), r.edge(), r.interior(), 0.0]);
            (EFFECT_LEVEL, 1)
        }
        cherenkov::BackdropEffect::Shader(s) => {
            let mut count = 0;
            for chunk in s.uniforms.chunks(4) {
                let mut v = [0.0; 4];
                v[..chunk.len()].copy_from_slice(chunk);
                push(stops, v);
                count += 1;
            }
            (EFFECT_SHADER, count)
        }
    }
}

/// Whether `transform` keeps axis-aligned rectangles axis-aligned (a
/// scale, translation, or quarter turn): a rect clip under it stays a
/// device-aligned rectangle.
pub(super) fn axis_aligned(transform: Affine) -> bool {
    let [c0, c1, c2, c3, _, _] = transform.as_coeffs();
    (c1 == 0.0 && c2 == 0.0) || (c0 == 0.0 && c3 == 0.0)
}

/// The device-space bounding box of `clip` under `transform` — the shape
/// the merged clip machinery would clip against, any transform.
fn clip_device_bounds(transform: Affine, clip: &ShapeData) -> Result<Rect, RenderError> {
    let (local, extra) = match clip {
        ShapeData::Rect(r) => (*r, Affine::IDENTITY),
        ShapeData::Path { elements, .. } => {
            let path = elements.iter().copied().collect::<BezPath>();
            (kurbo::Shape::bounding_box(&path), Affine::IDENTITY)
        }
        _ => match box_shape(clip)? {
            Some(boxed) => (boxed.bounds, boxed.extra),
            None => return Ok(Rect::ZERO),
        },
    };
    let t = transform * extra;
    let corners = [
        Point::new(local.x0, local.y0),
        Point::new(local.x1, local.y0),
        Point::new(local.x0, local.y1),
        Point::new(local.x1, local.y1),
    ]
    .map(|p| t * p);
    let (mut min, mut max) = (corners[0], corners[0]);
    for p in &corners[1..] {
        min.x = min.x.min(p.x);
        min.y = min.y.min(p.y);
        max.x = max.x.max(p.x);
        max.y = max.y.max(p.y);
    }
    Ok(Rect::new(min.x, min.y, max.x, max.y))
}

/// The device-space rectangle of a rect under an axis-aligned transform.
fn device_rect(t: Affine, r: Rect) -> Rect {
    let p0 = t * Point::new(r.x0, r.y0);
    let p1 = t * Point::new(r.x1, r.y1);
    Rect::new(
        p0.x.min(p1.x),
        p0.y.min(p1.y),
        p0.x.max(p1.x),
        p0.y.max(p1.y),
    )
}

/// The globals uniform for one pass: `size` is the target region's pixel
/// size, `origin` its device-space origin and `space` the space its
/// premultiplied pixels are stored in.
pub const fn globals(size: [f32; 2], origin: [f32; 2], space: cherenkov::BlendSpace) -> Globals {
    Globals {
        attachment_origin: origin,
        size,
        origin,
        space: space_code(space),
        pad: 0,
    }
}

/// A space as the shaders code it: `SPACE_LINEAR` (0) or `SPACE_SRGB` (1).
pub const fn space_code(space: cherenkov::BlendSpace) -> u32 {
    match space {
        cherenkov::BlendSpace::Linear => 0,
        cherenkov::BlendSpace::SrgbEncoded => 1,
    }
}

/// Packs 4 device-space vertices into `inst.shape` without touching `inst.inner`.
#[inline]
const fn pack_device_quad(inst: &mut Instance, verts: &[Point; 4]) {
    inst.shape = Shape {
        half: [f32_f64(verts[0].x), f32_f64(verts[0].y)],
        aspect: f32_f64(verts[1].x),
        exponent: f32_f64(verts[1].y),
        radii: [
            f32_f64(verts[2].x),
            f32_f64(verts[2].y),
            f32_f64(verts[3].x),
            f32_f64(verts[3].y),
        ],
    };
}

/// Packs 3 device-space vertices into `inst.shape` without touching `inst.inner`.
#[inline]
const fn pack_device_tri(inst: &mut Instance, verts: &[Point; 3]) {
    inst.shape = Shape {
        half: [f32_f64(verts[0].x), f32_f64(verts[0].y)],
        aspect: f32_f64(verts[1].x),
        exponent: f32_f64(verts[1].y),
        radii: [f32_f64(verts[2].x), f32_f64(verts[2].y), 0.0, 0.0],
    };
}

/// Packs up to 8 device-space vertices inline into `inst.shape` and
/// `inst.inner`, matching `unpack_verts` in `shader.wgsl`.
#[derive(Clone, Copy)]
struct StreamTransform {
    coeffs: [f64; 6],
    axis_aligned: bool,
    det: f64,
    iso_scale: Option<f64>,
    margin: f64,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
impl StreamTransform {
    #[inline]
    fn from_affine(transform: Affine) -> Self {
        let coeffs = transform.as_coeffs();
        let [t0, t1, t2, t3, _, _] = coeffs;
        Self {
            coeffs,
            axis_aligned: t1 == 0.0 && t2 == 0.0,
            det: t0.mul_add(t3, -(t1 * t2)),
            iso_scale: isotropic_scale(transform),
            margin: aa_margin(transform),
        }
    }
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
enum StreamConvex {
    Unsupported,
    Culled,
    Emit(Instance),
}

/// Single-pass `f32` streaming fast path for unclipped strictly convex
/// solid-paint `3..=8`-vertex polygons.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
#[inline]
#[expect(
    clippy::too_many_lines,
    clippy::float_cmp,
    reason = "single-pass f32 convex polygon streaming fast path with exact unit-opacity check"
)]
fn streaming_convex_path_instance(
    elements: &[PathEl],
    color: [f32; 4],
    st: &StreamTransform,
    vis: Option<Rect>,
) -> StreamConvex {
    if !st.det.is_finite() || st.det.abs() <= 1e-12 || elements.len() < 3 || elements.len() > 11 {
        return StreamConvex::Unsupported;
    }
    let mut iter = elements.iter();
    let Some(&PathEl::MoveTo(first)) = iter.next() else {
        return StreamConvex::Unsupported;
    };
    let [t0, t1, t2, t3, t4, t5] = st.coeffs;
    let map_pt = |p: Point| -> [f32; 2] {
        if st.axis_aligned {
            [f32_f64(t0.mul_add(p.x, t4)), f32_f64(t3.mul_add(p.y, t5))]
        } else {
            [
                f32_f64(t0.mul_add(p.x, t2.mul_add(p.y, t4))),
                f32_f64(t1.mul_add(p.x, t3.mul_add(p.y, t5))),
            ]
        }
    };
    let p0 = map_pt(first);
    if !p0[0].is_finite() || !p0[1].is_finite() {
        return StreamConvex::Unsupported;
    }
    let mut dev = [[0.0_f32; 2]; 8];
    dev[0] = p0;
    let mut n = 1_usize;
    let mut closed = false;
    let mut min_x = p0[0];
    let mut min_y = p0[1];
    let mut max_x = p0[0];
    let mut max_y = p0[1];
    for &el in iter {
        if closed {
            return StreamConvex::Unsupported;
        }
        match el {
            PathEl::LineTo(p) => {
                let dp = map_pt(p);
                if !dp[0].is_finite() || !dp[1].is_finite() {
                    return StreamConvex::Unsupported;
                }
                let prev = dev[n - 1];
                let dx = dp[0] - prev[0];
                let dy = dp[1] - prev[1];
                if dx.mul_add(dx, dy * dy) <= 1e-10 {
                    continue;
                }
                if n >= 2 {
                    let fx = dp[0] - dev[0][0];
                    let fy = dp[1] - dev[0][1];
                    if fx.mul_add(fx, fy * fy) <= 1e-10 {
                        continue;
                    }
                }
                if n == 8 {
                    return StreamConvex::Unsupported;
                }
                dev[n] = dp;
                n += 1;
                min_x = min_x.min(dp[0]);
                min_y = min_y.min(dp[1]);
                max_x = max_x.max(dp[0]);
                max_y = max_y.max(dp[1]);
            }
            PathEl::ClosePath => closed = true,
            PathEl::MoveTo(_) | PathEl::QuadTo(..) | PathEl::CurveTo(..) => {
                return StreamConvex::Unsupported;
            }
        }
    }
    if n >= 2 {
        let fx = dev[n - 1][0] - dev[0][0];
        let fy = dev[n - 1][1] - dev[0][1];
        if fx.mul_add(fx, fy * fy) <= 1e-10 {
            n -= 1;
        }
    }
    if !(3..=8).contains(&n) {
        return StreamConvex::Unsupported;
    }
    let x0 = (min_x - 1.0).floor();
    let y0 = (min_y - 1.0).floor();
    let x1 = (max_x + 1.0).ceil();
    let y1 = (max_y + 1.0).ceil();
    if let Some(v) = vis
        && (f64::from(x1) <= v.x0
            || f64::from(x0) >= v.x1
            || f64::from(y1) <= v.y0
            || f64::from(y0) >= v.y1)
    {
        return StreamConvex::Culled;
    }
    let mut area2 = 0.0_f32;
    let mut pos_count = 0_usize;
    let mut neg_count = 0_usize;
    let mut wraps = 0_u32;
    let mut e1x = dev[1][0] - dev[0][0];
    let mut e1y = dev[1][1] - dev[0][1];
    let mut e1_len2 = e1x.mul_add(e1x, e1y * e1y);
    let mut prev_upper = e1y > 0.0 || (e1y == 0.0 && e1x > 0.0);
    for k in 0..n {
        let a = dev[k];
        let b_idx = if k + 1 == n { 0 } else { k + 1 };
        let b = dev[b_idx];
        let c_idx = if b_idx + 1 == n { 0 } else { b_idx + 1 };
        let c = dev[c_idx];
        area2 += a[0].mul_add(b[1], -(b[0] * a[1]));
        let e2x = c[0] - b[0];
        let e2y = c[1] - b[1];
        let e2_len2 = e2x.mul_add(e2x, e2y * e2y);
        let cross = e1x.mul_add(e2y, -(e1y * e2x));
        let scale = e1_len2 * e2_len2;
        if scale <= 1e-12 || cross * cross <= 1e-10 * scale {
            return StreamConvex::Unsupported;
        }
        if cross > 0.0 {
            pos_count += 1;
        } else {
            neg_count += 1;
        }
        let next_upper = e2y > 0.0 || (e2y == 0.0 && e2x > 0.0);
        if next_upper != prev_upper {
            wraps += 1;
            prev_upper = next_upper;
        }
        e1x = e2x;
        e1y = e2y;
        e1_len2 = e2_len2;
    }
    if area2.abs() <= 1e-4 || wraps != 2 || (pos_count != n && neg_count != n) {
        return StreamConvex::Unsupported;
    }
    if neg_count == n {
        dev[..n].reverse();
    }
    let mut inst = Instance::new(KIND_CONVEX);
    inst.bounds = [x0, y0, x1, y1];
    pack_device_vertices32(&mut inst, &dev[..n]);
    inst.color = color;
    inst.meta[1] = PAINT_SOLID;
    #[expect(clippy::cast_precision_loss, reason = "n is in 3..=8")]
    {
        inst.uv[0] = n as f32;
    }
    let opaque_solid =
        color[3] * inst.params[1] == 1.0 && (max_x - min_x) >= 6.0 && (max_y - min_y) >= 6.0;
    let (inset_ok, outset_ok) = convex_hull_flags32(&dev[..n], opaque_solid);
    let flags: u16 = u16::from(inset_ok) | (u16::from(outset_ok) << 10);
    inst.uv[1] = f32::from(flags);
    StreamConvex::Emit(inst)
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct ParallelLayerAcc {
    color_range: super::present::ColorRange,
    vertex_flags: u8,
    has_analytic_path: bool,
    has_opaque_interior: bool,
    opaque_area: f32,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::suboptimal_flops,
    reason = "self-contained parallel streaming leaf lowerer matching serial stream_commands"
)]
fn stream_layer_parallel_into(
    commands: &[cherenkov::Command],
    initial_transform: Affine,
    command_revision: u64,
    vis: Option<Rect>,
    maybe_coverage: bool,
    need_area: bool,
    compute_first_sig: bool,
    instances: &mut InstanceBuf,
    out_commands: &mut Vec<super::damage::Command>,
    tier_scratch: &mut Vec<TierPromotion>,
) -> Option<ParallelLayerAcc> {
    let mut acc = ParallelLayerAcc {
        color_range: super::present::ColorRange::Standard,
        vertex_flags: 0,
        has_analytic_path: false,
        has_opaque_interior: false,
        opaque_area: 0.0,
    };
    let mut transform = initial_transform;
    let mut transform_stack = [Affine::IDENTITY; 8];
    let mut transform_depth = 0_usize;
    let mut st = StreamTransform::from_affine(transform);
    let record_fill = |inst: &Instance,
                       inst_idx: usize,
                       acc: &mut ParallelLayerAcc,
                       tier_scratch: &mut Vec<TierPromotion>| {
        if (acc.vertex_flags & PASS_GENERAL_SHAPE) == 0
            && ((inst.shape.radii[0].to_bits()
                | inst.shape.radii[1].to_bits()
                | inst.shape.radii[2].to_bits()
                | inst.shape.radii[3].to_bits()
                | inst.affine[1].to_bits()
                | inst.affine[2].to_bits())
                & 0x7fff_ffff)
                != 0
        {
            acc.vertex_flags |= PASS_GENERAL_SHAPE;
        }
        if maybe_coverage {
            if inst.color[3] * inst.params[1] == 1.0 {
                acc.has_opaque_interior = true;
                if need_area {
                    let bw = (inst.bounds[2] - inst.bounds[0]).max(0.0);
                    let bh = (inst.bounds[3] - inst.bounds[1]).max(0.0);
                    let det =
                        (inst.affine[0] * inst.affine[3] - inst.affine[1] * inst.affine[2]).abs();
                    acc.opaque_area += bw * bh * det;
                }
            }
            if inst.shape.exponent == 2.0 && inst.shape.radii == [inst.shape.half[0]; 4] {
                acc.vertex_flags |= PASS_OUTSET_HULL | PASS_OPAQUE_POLYGON;
            }
            let tier = interior_tier(inst);
            if tier != 0 {
                tier_scratch.push(TierPromotion {
                    src_index: instance_index(inst_idx),
                    tier,
                    orig_meta3: inst.meta[3],
                    affine: inst.affine,
                    bounds: inst.bounds,
                    shape: inst.shape,
                    color: inst.color,
                    params: inst.params,
                });
            }
        }
    };
    let record_convex = |inst: &Instance, acc: &mut ParallelLayerAcc| {
        acc.has_analytic_path = true;
        let flags = inst.uv[1] as u32;
        if inst.uv[0] > 4.0 && (flags & 1024) != 0 {
            acc.vertex_flags |= PASS_OUTSET_HULL;
        }
        if inst.uv[0] > 4.0 && (flags & 1) != 0 {
            acc.vertex_flags |= PASS_OPAQUE_POLYGON;
        }
        if maybe_coverage && inst.color[3] * inst.params[1] == 1.0 && (flags & 1) != 0 {
            acc.has_opaque_interior = true;
            if need_area {
                let bw = (inst.bounds[2] - inst.bounds[0]).max(0.0);
                let bh = (inst.bounds[3] - inst.bounds[1]).max(0.0);
                acc.opaque_area += bw * bh;
            }
        }
    };

    for cmd in commands {
        match cmd {
            cherenkov::Command::BeginTransform {
                transform: local, ..
            } => {
                if transform_depth >= transform_stack.len() {
                    return None;
                }
                transform_stack[transform_depth] = transform;
                transform_depth += 1;
                transform *= *local;
                st = StreamTransform::from_affine(transform);
                continue;
            }
            cherenkov::Command::End => {
                if transform_depth == 0 {
                    return None;
                }
                transform_depth -= 1;
                transform = transform_stack[transform_depth];
                st = StreamTransform::from_affine(transform);
                continue;
            }
            _ => {}
        }
        let cmd_inst_start = instances.len();
        let mut command_bounds = super::damage::UNSET_BOUNDS;
        match cmd {
            cherenkov::Command::Fill {
                shape,
                paint: cherenkov::Paint::Solid(color),
            } => {
                let c = color.components;
                acc.color_range = acc.color_range.max(super::content_range::working(c, 1.0));
                match shape {
                    ShapeData::Path { elements, .. } => {
                        match streaming_convex_path_instance(elements, c, &st, vis) {
                            StreamConvex::Unsupported => return None,
                            StreamConvex::Culled => {}
                            StreamConvex::Emit(inst) => {
                                command_bounds = inst.bounds;
                                record_convex(&inst, &mut acc);
                                instances.push_ref(&inst);
                            }
                        }
                    }
                    ShapeData::Ellipse(ellipse) => {
                        let (radii, rot) = ellipse.radii_and_rotation();
                        let (rad_x, rad_y) = (radii.x, radii.y);
                        if rad_x > 0.0 && rad_y > 0.0 {
                            let center = ellipse.center();
                            let (ee, ef) = (center.x, center.y);
                            let [t0, t1, t2, t3, t4, t5] = st.coeffs;
                            let (center_x, center_y) = if st.axis_aligned {
                                (t0.mul_add(ee, t4), t3.mul_add(ef, t5))
                            } else {
                                (
                                    t0.mul_add(ee, t2.mul_add(ef, t4)),
                                    t1.mul_add(ee, t3.mul_add(ef, t5)),
                                )
                            };
                            let (a0, a1, a2, a3, axis_aligned) = if rot == 0.0 {
                                (t0, t1, t2, t3, st.axis_aligned)
                            } else {
                                let (sin_r, cos_r) = rot.sin_cos();
                                (
                                    t0.mul_add(cos_r, t2 * sin_r),
                                    t1.mul_add(cos_r, t3 * sin_r),
                                    t2.mul_add(cos_r, -(t0 * sin_r)),
                                    t3.mul_add(cos_r, -(t1 * sin_r)),
                                    false,
                                )
                            };
                            let bx = rad_x + st.margin;
                            let by = rad_y + st.margin;
                            let (rx, ry) = if axis_aligned {
                                (a0.abs() * bx, a3.abs() * by)
                            } else {
                                (
                                    a0.abs().mul_add(bx, a2.abs() * by),
                                    a1.abs().mul_add(bx, a3.abs() * by),
                                )
                            };
                            let dx0 = center_x - rx;
                            let dy0 = center_y - ry;
                            let dx1 = center_x + rx;
                            let dy1 = center_y + ry;
                            if vis.is_none_or(|v| {
                                dx1 > v.x0 && dx0 < v.x1 && dy1 > v.y0 && dy0 < v.y1
                            }) {
                                command_bounds =
                                    [f32_f64(dx0), f32_f64(dy0), f32_f64(dx1), f32_f64(dy1)];
                                let mut inst = Instance::new(KIND_FILL);
                                inst.affine = [
                                    f32_f64(a0),
                                    f32_f64(a1),
                                    f32_f64(a2),
                                    f32_f64(a3),
                                    f32_f64(center_x),
                                    f32_f64(center_y),
                                    0.0,
                                    0.0,
                                ];
                                let bxf = f32_f64(bx);
                                let byf = f32_f64(by);
                                let af = f32_f64(rad_x);
                                inst.bounds = [-bxf, -byf, bxf, byf];
                                inst.shape = Shape {
                                    half: [af, f32_f64(rad_y)],
                                    aspect: f32_f64(rad_y / rad_x),
                                    exponent: 2.0,
                                    radii: [af; 4],
                                };
                                inst.color = c;
                                inst.meta[1] = PAINT_SOLID;
                                let idx = instances.len();
                                record_fill(&inst, idx, &mut acc, tier_scratch);
                                instances.push_ref(&inst);
                            }
                        }
                    }
                    _ => return None,
                }
            }
            cherenkov::Command::Stroke {
                shape,
                stroke,
                paint: cherenkov::Paint::Solid(color),
            } => {
                if cherenkov::lowering::check_dashes(stroke).is_err() {
                    return None;
                }
                let c = color.components;
                acc.color_range = acc.color_range.max(super::content_range::working(c, 1.0));
                let hw = stroke.width * 0.5;
                match shape {
                    ShapeData::Line(line)
                        if stroke.dash_pattern.is_empty() && stroke.start_cap == stroke.end_cap =>
                    {
                        let span = line.p1 - line.p0;
                        let len = span.hypot();
                        if len > 0.0 && hw > 0.0 {
                            let mid_x = f64::midpoint(line.p0.x, line.p1.x);
                            let mid_y = f64::midpoint(line.p0.y, line.p1.y);
                            let inv = len.recip();
                            let dx = span.x * inv;
                            let dy = span.y * inv;
                            let half_x = match stroke.start_cap {
                                kurbo::Cap::Butt => len * 0.5,
                                _ => len.mul_add(0.5, hw),
                            };
                            let [t0, t1, t2, t3, t4, t5] = st.coeffs;
                            let (a0, a1, a2, a3, a4, a5) = if st.axis_aligned {
                                (
                                    t0 * dx,
                                    t3 * dy,
                                    -(t0 * dy),
                                    t3 * dx,
                                    t0.mul_add(mid_x, t4),
                                    t3.mul_add(mid_y, t5),
                                )
                            } else {
                                (
                                    t0.mul_add(dx, t2 * dy),
                                    t1.mul_add(dx, t3 * dy),
                                    t2.mul_add(dx, -(t0 * dy)),
                                    t3.mul_add(dx, -(t1 * dy)),
                                    t0.mul_add(mid_x, t2.mul_add(mid_y, t4)),
                                    t1.mul_add(mid_x, t3.mul_add(mid_y, t5)),
                                )
                            };
                            let bx = half_x + st.margin;
                            let by = hw + st.margin;
                            let rx = a0.abs().mul_add(bx, a2.abs() * by);
                            let ry = a1.abs().mul_add(bx, a3.abs() * by);
                            let dx0 = a4 - rx;
                            let dy0 = a5 - ry;
                            let dx1 = a4 + rx;
                            let dy1 = a5 + ry;
                            if vis.is_none_or(|v| {
                                dx1 > v.x0 && dx0 < v.x1 && dy1 > v.y0 && dy0 < v.y1
                            }) {
                                if a1 == 0.0 && a2 == 0.0 && (rx * ry * 4.0) >= 4096.0 {
                                    return None;
                                }
                                command_bounds =
                                    [f32_f64(dx0), f32_f64(dy0), f32_f64(dx1), f32_f64(dy1)];
                                let hwf = f32_f64(hw);
                                let half = [f32_f64(half_x), hwf];
                                let radii = if stroke.start_cap == kurbo::Cap::Round {
                                    [hwf; 4]
                                } else {
                                    [0.0; 4]
                                };
                                let mut inst = Instance::new(KIND_FILL);
                                inst.affine = [
                                    f32_f64(a0),
                                    f32_f64(a1),
                                    f32_f64(a2),
                                    f32_f64(a3),
                                    f32_f64(a4),
                                    f32_f64(a5),
                                    0.0,
                                    0.0,
                                ];
                                let bxf = f32_f64(bx);
                                let byf = f32_f64(by);
                                inst.bounds = [-bxf, -byf, bxf, byf];
                                inst.shape = Shape {
                                    half,
                                    aspect: 1.0,
                                    exponent: 2.0,
                                    radii,
                                };
                                inst.color = c;
                                inst.meta[1] = PAINT_SOLID;
                                let idx = instances.len();
                                record_fill(&inst, idx, &mut acc, tier_scratch);
                                instances.push_ref(&inst);
                            }
                        }
                    }
                    ShapeData::Path { elements, .. }
                        if c[3] == 1.0 && elements.len() < STREAM_POLYLINE_CACHE_MIN_ELEMENTS =>
                    {
                        let scale = st.iso_scale?;
                        let mut work_inst = Instance::new(KIND_CONVEX);
                        work_inst.color = c;
                        work_inst.meta[1] = PAINT_SOLID;
                        let bounds = emit_streaming_opaque_polyline_into(
                            elements,
                            stroke,
                            st.coeffs,
                            st.axis_aligned,
                            scale,
                            vis,
                            &work_inst,
                            instances,
                        )?;
                        if instances.len() > cmd_inst_start {
                            command_bounds = bounds;
                            record_convex(&work_inst, &mut acc);
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        let first_sig = (compute_first_sig && instances.len() > cmd_inst_start)
            .then(|| super::damage::instance_signature(&instances[cmd_inst_start], &[]));
        out_commands.push(super::damage::Command {
            instances_end: instances.len(),
            revision: command_revision,
            bounds: command_bounds,
            first_sig,
        });
    }
    if transform_depth != 0 {
        return None;
    }
    Some(acc)
}

#[inline]
fn pack_device_vertices32(inst: &mut Instance, verts: &[[f32; 2]]) {
    let v = |i: usize| -> [f32; 2] { verts.get(i).copied().unwrap_or([0.0, 0.0]) };
    let [v0x, v0y] = v(0);
    let [v1x, v1y] = v(1);
    let [v2x, v2y] = v(2);
    let [v3x, v3y] = v(3);
    let [v4x, v4y] = v(4);
    let [v5x, v5y] = v(5);
    let [v6x, v6y] = v(6);
    let [v7x, v7y] = v(7);
    inst.shape = Shape {
        half: [v0x, v0y],
        aspect: v1x,
        exponent: v1y,
        radii: [v2x, v2y, v3x, v3y],
    };
    inst.inner = Shape {
        half: [v4x, v4y],
        aspect: v5x,
        exponent: v5y,
        radii: [v6x, v6y, v7x, v7y],
    };
}

#[inline]
fn convex_hull_flags32(dev: &[[f32; 2]], check_inset: bool) -> (bool, bool) {
    let n = dev.len();
    if !(3..=8).contains(&n) {
        return (false, false);
    }
    if !check_inset {
        let mut e0x = dev[0][0] - dev[n - 1][0];
        let mut e0y = dev[0][1] - dev[n - 1][1];
        let mut len2_0 = e0x.mul_add(e0x, e0y * e0y);
        if len2_0 <= 1e-10 {
            return (false, false);
        }
        for k in 0..n {
            let next = if k + 1 == n { 0 } else { k + 1 };
            let e1x = dev[next][0] - dev[k][0];
            let e1y = dev[next][1] - dev[k][1];
            let len2_1 = e1x.mul_add(e1x, e1y * e1y);
            if len2_1 <= 1e-10 {
                return (false, false);
            }
            let cross = e0x.mul_add(e1y, -(e0y * e1x));
            if cross <= 0.0 || cross * cross <= 0.0025 * (len2_0 * len2_1) {
                return (false, false);
            }
            e0x = e1x;
            e0y = e1y;
            len2_0 = len2_1;
        }
        return (false, true);
    }
    let mut nx = [0.0_f32; 8];
    let mut ny = [0.0_f32; 8];
    let mut rhs = [0.0_f32; 8];
    let mut ex = [0.0_f32; 8];
    let mut ey = [0.0_f32; 8];
    for k in 0..n {
        let next = if k + 1 == n { 0 } else { k + 1 };
        let dx = dev[next][0] - dev[k][0];
        let dy = dev[next][1] - dev[k][1];
        let len2 = dx.mul_add(dx, dy * dy);
        if len2 <= 1e-10 {
            return (false, false);
        }
        let inv_len = len2.sqrt().recip();
        let nkx = dy * inv_len;
        let nky = -dx * inv_len;
        ex[k] = dx;
        ey[k] = dy;
        nx[k] = nkx;
        ny[k] = nky;
        let h = 0.5_f32.mul_add(nkx.abs() + nky.abs(), 0.01);
        rhs[k] = nkx.mul_add(dev[k][0], nky * dev[k][1]) - h;
    }
    let mut num_x = [0.0_f32; 8];
    let mut num_y = [0.0_f32; 8];
    let mut det = [0.0_f32; 8];
    let mut inset_ok = true;
    let mut outset_ok = true;
    for k in 0..n {
        let prev = if k == 0 { n - 1 } else { k - 1 };
        let n0x = nx[prev];
        let n0y = ny[prev];
        let n1x = nx[k];
        let n1y = ny[k];
        let d = n0x.mul_add(n1y, -(n0y * n1x));
        if d <= 0.05 {
            outset_ok = false;
        }
        if inset_ok {
            if d <= 1e-4 {
                inset_ok = false;
            } else {
                let r0 = rhs[prev];
                let r1 = rhs[k];
                det[k] = d;
                num_x[k] = r0.mul_add(n1y, -(n0y * r1));
                num_y[k] = n0x.mul_add(r1, -(r0 * n1x));
            }
        }
    }
    if inset_ok {
        for k in 0..n {
            let next = if k + 1 == n { 0 } else { k + 1 };
            let dk = det[k];
            let dn = det[next];
            let ix = num_x[next].mul_add(dk, -(num_x[k] * dn));
            let iy = num_y[next].mul_add(dk, -(num_y[k] * dn));
            if ix.mul_add(ex[k], iy * ey[k]) <= 0.0 {
                inset_ok = false;
                break;
            }
        }
    }
    (inset_ok, outset_ok)
}

fn pack_device_vertices(inst: &mut Instance, verts: &[Point]) {
    let v = |i: usize| -> [f32; 2] {
        verts
            .get(i)
            .map_or([0.0, 0.0], |p| [f32_f64(p.x), f32_f64(p.y)])
    };
    let [v0x, v0y] = v(0);
    let [v1x, v1y] = v(1);
    let [v2x, v2y] = v(2);
    let [v3x, v3y] = v(3);
    let [v4x, v4y] = v(4);
    let [v5x, v5y] = v(5);
    let [v6x, v6y] = v(6);
    let [v7x, v7y] = v(7);
    inst.shape = Shape {
        half: [v0x, v0y],
        aspect: v1x,
        exponent: v1y,
        radii: [v2x, v2y, v3x, v3y],
    };
    inst.inner = Shape {
        half: [v4x, v4y],
        aspect: v5x,
        exponent: v5y,
        radii: [v6x, v6y, v7x, v7y],
    };
}

/// Checks whether the AA-inset polygon (`vs_opaque`) and the 1px-outset
/// convex hull (`vs_partial_analytic`) of a positive-area convex polygon
/// (`3..=8` device-space vertices) are both well-conditioned and can be
/// emitted in O(1) per vertex with zero loops or local arrays.
#[inline]
fn convex_hull_flags(dev: &[Point], check_inset: bool) -> (bool, bool) {
    let n = dev.len();
    if !(3..=8).contains(&n) {
        return (false, false);
    }
    if !check_inset {
        let mut e0 = dev[0] - dev[n - 1];
        let mut len2_0 = e0.hypot2();
        if len2_0 <= 1e-10 {
            return (false, false);
        }
        for k in 0..n {
            let next = if k + 1 == n { 0 } else { k + 1 };
            let e1 = dev[next] - dev[k];
            let len2_1 = e1.hypot2();
            if len2_1 <= 1e-10 {
                return (false, false);
            }
            let cross = e0.cross(e1);
            if cross <= 0.0 || cross * cross <= 0.0025 * (len2_0 * len2_1) {
                return (false, false);
            }
            e0 = e1;
            len2_0 = len2_1;
        }
        return (false, true);
    }
    let mut nx = [0.0_f32; 8];
    let mut ny = [0.0_f32; 8];
    let mut rhs = [0.0_f32; 8];
    let mut ex = [0.0_f32; 8];
    let mut ey = [0.0_f32; 8];
    for k in 0..n {
        let next = if k + 1 == n { 0 } else { k + 1 };
        let dx = f32_f64(dev[next].x - dev[k].x);
        let dy = f32_f64(dev[next].y - dev[k].y);
        let len2 = dx.mul_add(dx, dy * dy);
        if len2 <= 1e-10 {
            return (false, false);
        }
        let inv_len = len2.sqrt().recip();
        let nkx = dy * inv_len;
        let nky = -dx * inv_len;
        ex[k] = dx;
        ey[k] = dy;
        nx[k] = nkx;
        ny[k] = nky;
        let h = 0.5_f32.mul_add(nkx.abs() + nky.abs(), 0.01);
        rhs[k] = nkx.mul_add(f32_f64(dev[k].x), nky * f32_f64(dev[k].y)) - h;
    }
    let mut num_x = [0.0_f32; 8];
    let mut num_y = [0.0_f32; 8];
    let mut det = [0.0_f32; 8];
    let mut inset_ok = true;
    let mut outset_ok = true;
    for k in 0..n {
        let prev = if k == 0 { n - 1 } else { k - 1 };
        let n0x = nx[prev];
        let n0y = ny[prev];
        let n1x = nx[k];
        let n1y = ny[k];
        let d = n0x.mul_add(n1y, -(n0y * n1x));
        if d <= 0.05 {
            outset_ok = false;
        }
        if inset_ok {
            if d <= 1e-4 {
                inset_ok = false;
            } else {
                let r0 = rhs[prev];
                let r1 = rhs[k];
                det[k] = d;
                num_x[k] = r0.mul_add(n1y, -(n0y * r1));
                num_y[k] = n0x.mul_add(r1, -(r0 * n1x));
            }
        }
    }
    if inset_ok {
        // Since `det[k] > 0` and `det[next] > 0`, cross-multiplying tests
        // `(inset[next] - inset[k]).dot(edge) > 0` without any per-vertex division.
        for k in 0..n {
            let next = if k + 1 == n { 0 } else { k + 1 };
            let dk = det[k];
            let dn = det[next];
            let ix = num_x[next].mul_add(dk, -(num_x[k] * dn));
            let iy = num_y[next].mul_add(dk, -(num_y[k] * dn));
            if ix.mul_add(ex[k], iy * ey[k]) <= 0.0 {
                inset_ok = false;
                break;
            }
        }
    }
    (inset_ok, outset_ok)
}

/// Returns the uniform scale factor if `aff` is a similarity transform
/// (uniform scale, rotation, reflection, translation) with finite positive
/// scale; `None` for shear, anisotropic scale, or degeneracy.
#[inline]
fn isotropic_scale(aff: Affine) -> Option<f64> {
    let [a, b, c, d, ..] = aff.as_coeffs();
    let s0 = a.mul_add(a, b * b);
    let s1 = c.mul_add(c, d * d);
    if !s0.is_finite() || !s1.is_finite() || s0 <= 1e-18 || s1 <= 1e-18 {
        return None;
    }
    let ortho = a.mul_add(c, b * d);
    let max_s = s0.max(s1);
    if (s0 - s1).abs() > 1e-5 * max_s || ortho.abs() > 1e-5 * max_s {
        return None;
    }
    Some(s0.sqrt())
}

const fn cap_code(cap: kurbo::Cap) -> u32 {
    match cap {
        kurbo::Cap::Butt => 0,
        kurbo::Cap::Round => 1,
        kurbo::Cap::Square => 2,
    }
}

const fn join_code(join: kurbo::Join) -> u32 {
    match join {
        kurbo::Join::Bevel => 0,
        kurbo::Join::Miter => 1,
        kurbo::Join::Round => 2,
    }
}

/// Upper element bound for streaming single-subpath opaque straight polylines
/// directly into `KIND_CONVEX` pieces. Above 4,096 elements (~8K–16K instances)
/// the compute coverage arena scales better with viewport size than per-segment
/// convex instances.
const MAX_ANALYTIC_POLYLINE_ELEMENTS: usize = 4096;

/// One non-degenerate device-space segment of a straight polyline.
#[derive(Clone, Copy)]
struct PolylineSeg {
    a: Point,
    b: Point,
    t: Vec2,
    len: f64,
}

/// Local join classification between two consecutive polyline segments.
#[derive(Clone, Copy)]
enum PolylineJoin {
    /// Near-collinear continuation (`1 + cos(a) > 1e-4` and `|sin(a)| <= 1e-5`).
    Collinear,
    /// Gentle retracted miter join (`<= 90°`, within miter limit) fused
    /// directly into the two adjacent segment trapezoids along the exact
    /// bisector seam `(miter, inner)`, avoiding a separate join instance.
    FusedMiter {
        left_turn: bool,
        d_in: f64,
        inner: Point,
        miter: Point,
    },
    /// Retracted inner corner (`d_in < 0.49 * min(l0, l1)`).
    Retract {
        left_turn: bool,
        cos_a: f64,
        d_in: f64,
        inner: Point,
    },
    /// Bisector-split hairpin or near-180° foldback.
    Bisect {
        left_turn: bool,
        foldback: bool,
        cos_a: f64,
        u_cut: f64,
    },
}

/// Whether `commands` is a flat list of solid-paint leaf operations that can
/// stream directly into instances without building `prepared::Op` or
/// `Realization<Emission>` tables.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn can_stream_no_glyphs(commands: &[cherenkov::Command]) -> bool {
    if commands.len() <= 1 {
        return false;
    }
    let mut depth = 0_usize;
    let mut leaves = 0_usize;
    for cmd in commands {
        match cmd {
            cherenkov::Command::BeginTransform { .. } => {
                if depth >= 8 {
                    return false;
                }
                depth += 1;
            }
            cherenkov::Command::End => {
                let Some(prev) = depth.checked_sub(1) else {
                    return false;
                };
                depth = prev;
            }
            cherenkov::Command::Fill {
                shape,
                paint: cherenkov::Paint::Solid(_),
            } => {
                if let ShapeData::Path { elements, .. } = shape
                    && elements.len() > 10
                {
                    return false;
                }
                leaves += 1;
            }
            cherenkov::Command::Stroke {
                shape,
                stroke,
                paint: cherenkov::Paint::Solid(_),
            } => {
                if let ShapeData::Path { elements, .. } = shape
                    && elements.len() > 10
                    && !(stroke.dash_pattern.is_empty()
                        && matches!(stroke.join, kurbo::Join::Miter)
                        && matches!(elements.first(), Some(PathEl::MoveTo(_)))
                        && !matches!(elements.last(), Some(PathEl::ClosePath)))
                {
                    return false;
                }
                leaves += 1;
            }
            cherenkov::Command::Shadow {
                shape: ShapeData::Rect(_) | ShapeData::RoundedRect(_) | ShapeData::Circle(_),
                shadow,
            } => {
                if !(shadow.sigma.is_finite()
                    && shadow.sigma >= 0.0
                    && shadow.offset.x.is_finite()
                    && shadow.offset.y.is_finite()
                    && shadow.spread.is_finite())
                {
                    return false;
                }
                leaves += 1;
            }
            _ => return false,
        }
    }
    depth == 0 && leaves > 0
}

fn can_stream_directly(commands: &[cherenkov::Command], fonts: &FxHashMap<u64, FontData>) -> bool {
    if commands.len() <= 1 {
        return false;
    }
    let mut depth = 0_usize;
    let mut leaves = 0_usize;
    let mut last_font: Option<(u64, bool)> = None;
    for cmd in commands {
        match cmd {
            cherenkov::Command::BeginTransform { .. } => {
                if depth >= 8 {
                    return false;
                }
                depth += 1;
            }
            cherenkov::Command::End => {
                let Some(prev) = depth.checked_sub(1) else {
                    return false;
                };
                depth = prev;
            }
            cherenkov::Command::Fill {
                shape,
                paint: cherenkov::Paint::Solid(_),
            } => {
                if let ShapeData::Path { elements, .. } = shape
                    && elements.len() > 10
                {
                    return false;
                }
                leaves += 1;
            }
            cherenkov::Command::Stroke {
                shape,
                stroke,
                paint: cherenkov::Paint::Solid(_),
            } => {
                if let ShapeData::Path { elements, .. } = shape
                    && elements.len() > 10
                    && !(stroke.dash_pattern.is_empty()
                        && matches!(stroke.join, kurbo::Join::Miter)
                        && matches!(elements.first(), Some(PathEl::MoveTo(_)))
                        && !matches!(elements.last(), Some(PathEl::ClosePath)))
                {
                    return false;
                }
                leaves += 1;
            }
            cherenkov::Command::Shadow {
                shape: ShapeData::Rect(_) | ShapeData::RoundedRect(_) | ShapeData::Circle(_),
                shadow,
            } => {
                if !(shadow.sigma.is_finite()
                    && shadow.sigma >= 0.0
                    && shadow.offset.x.is_finite()
                    && shadow.offset.y.is_finite()
                    && shadow.spread.is_finite())
                {
                    return false;
                }
                leaves += 1;
            }
            cherenkov::Command::Glyphs {
                run,
                paint: cherenkov::Paint::Solid(_),
            } => {
                if !matches!(run.style, cherenkov::GlyphStyle::Fill) {
                    return false;
                }
                let font_raw = run.font.raw();
                let font_ok = match last_font {
                    Some((id, ok)) if id == font_raw => ok,
                    _ => {
                        let ok = fonts
                            .get(&font_raw)
                            .is_some_and(|font| !font.has_colr && !font.has_bitmap);
                        last_font = Some((font_raw, ok));
                        ok
                    }
                };
                if !font_ok {
                    return false;
                }
                leaves += 1;
            }
            _ => return false,
        }
    }
    depth == 0 && leaves > 1
}

#[derive(Clone, Copy)]
struct Seg32 {
    a: [f32; 2],
    b: [f32; 2],
    t: [f32; 2],
    len: f32,
}

#[derive(Clone, Copy)]
enum StreamJoin32 {
    Collinear,
    FusedMiter {
        left_turn: bool,
        d_in: f32,
        inner: [f32; 2],
        miter: [f32; 2],
    },
    Retract {
        left_turn: bool,
        cos_a: f32,
        d_in: f32,
        inner: [f32; 2],
    },
    Bisect {
        left_turn: bool,
        foldback: bool,
        cos_a: f32,
        u_cut: f32,
    },
}

#[inline]
#[expect(
    clippy::suboptimal_flops,
    reason = "mul_add calls libm fmaf on baseline x86-64 without +fma"
)]
fn classify_stream_join32(
    prev: Seg32,
    prev_is_open_start: bool,
    cur: Seg32,
    cur_is_open_end: bool,
    dev_hw: f32,
    can_fuse_miter: bool,
    ml2: f32,
) -> StreamJoin32 {
    let cross = prev.t[0] * cur.t[1] - prev.t[1] * cur.t[0];
    let cos_a = prev.t[0] * cur.t[0] + prev.t[1] * cur.t[1];
    let denom = 1.0 + cos_a;
    let foldback = denom <= 1e-4;
    if !foldback && cross.abs() <= 1e-5 {
        return StreamJoin32::Collinear;
    }
    let left_turn = cross >= 0.0;
    let inv = if foldback {
        f32::INFINITY
    } else {
        dev_hw / denom
    };
    let d_in = if foldback {
        f32::INFINITY
    } else {
        inv * cross.abs()
    };
    if !foldback && d_in < 0.49 * prev.len.min(cur.len) {
        let sgn = if left_turn { -1.0_f32 } else { 1.0_f32 };
        let ox = (-prev.t[1] - cur.t[1]) * (sgn * inv);
        let oy = (prev.t[0] + cur.t[0]) * (sgn * inv);
        let inner = [cur.a[0] - ox, cur.a[1] - oy];
        if can_fuse_miter && cos_a >= 0.0 && 2.0 <= ml2 * denom {
            return StreamJoin32::FusedMiter {
                left_turn,
                d_in,
                inner,
                miter: [cur.a[0] + ox, cur.a[1] + oy],
            };
        }
        return StreamJoin32::Retract {
            left_turn,
            cos_a,
            d_in,
            inner,
        };
    }
    let max_prev = if prev_is_open_start {
        prev.len
    } else {
        0.49 * prev.len
    };
    let max_cur = if cur_is_open_end {
        cur.len
    } else {
        0.49 * cur.len
    };
    StreamJoin32::Bisect {
        left_turn,
        foldback,
        cos_a,
        u_cut: max_prev.min(max_cur).min(d_in),
    }
}

#[derive(Clone, Copy)]
struct StreamStroke32 {
    hw: f32,
    ml2: f32,
    start_cap: kurbo::Cap,
    end_cap: kurbo::Cap,
    base_inner: Shape,
}

#[derive(Clone, Copy)]
struct StreamSegCtx32 {
    prev: Option<Seg32>,
    cur: Seg32,
    s_join: Option<StreamJoin32>,
    e_join: Option<StreamJoin32>,
    is_open_start: bool,
    is_open_end: bool,
}

#[inline]
const fn pack_quad32(inst: &mut Instance, v: [[f32; 2]; 4]) {
    inst.shape = Shape {
        half: v[0],
        aspect: v[1][0],
        exponent: v[1][1],
        radii: [v[2][0], v[2][1], v[3][0], v[3][1]],
    };
}

#[inline]
fn seg32_outside(s: Seg32, cull_rect: Option<[f32; 4]>) -> bool {
    cull_rect.is_some_and(|[x0, y0, x1, y1]| {
        (s.a[0] < x0 && s.b[0] < x0)
            || (s.a[0] > x1 && s.b[0] > x1)
            || (s.a[1] < y0 && s.b[1] < y0)
            || (s.a[1] > y1 && s.b[1] > y1)
    })
}

#[cold]
#[inline(never)]
fn emit_oriented_quad32(
    instances: &mut InstanceBuf,
    inst: &mut Instance,
    st: StreamStroke32,
    v: [[f32; 2]; 4],
    mask_and_cap: (u16, u16),
    caps: (Option<[f32; 2]>, Option<[f32; 2]>),
) {
    let (mask, cap_flags) = mask_and_cap;
    let (cap_start, cap_end) = caps;
    let ex = v[1][0] - v[0][0];
    let ey = v[1][1] - v[0][1];
    let len2 = ex.mul_add(ex, ey * ey);
    if len2 <= 1e-12 {
        return;
    }
    let len = len2.sqrt();
    let inv = len.recip();
    let tx = ex * inv;
    let ty = ey * inv;
    let nx = -ty;
    let ny = tx;
    let mut u_lo = 0.0_f32;
    let mut u_hi = len;
    let mut v_lo = 0.0_f32;
    let mut v_hi = 0.0_f32;
    for pt in &v[1..] {
        let dx = pt[0] - v[0][0];
        let dy = pt[1] - v[0][1];
        let pu = dx.mul_add(tx, dy * ty);
        let pv = dx.mul_add(nx, dy * ny);
        u_lo = u_lo.min(pu);
        u_hi = u_hi.max(pu);
        v_lo = v_lo.min(pv);
        v_hi = v_hi.max(pv);
    }
    if cap_start.is_some() {
        u_lo -= st.hw;
    }
    if cap_end.is_some() {
        u_hi += st.hw;
    }
    pack_quad32(inst, v);
    inst.bounds = [u_lo - 1.5, v_lo - 1.5, u_hi + 1.5, v_hi + 1.5];
    let flags: u16 = (mask << 1) | 512 | cap_flags;
    inst.uv[0] = 4.0;
    inst.uv[1] = f32::from(flags);
    if cap_start.is_some() || cap_end.is_some() {
        inst.inner = Shape {
            half: cap_start.unwrap_or([0.0, 0.0]),
            aspect: st.hw,
            exponent: 0.0,
            radii: [
                cap_end.map_or(0.0, |c| c[0]),
                cap_end.map_or(0.0, |c| c[1]),
                0.0,
                0.0,
            ],
        };
        instances.push(*inst);
        inst.inner = st.base_inner;
    } else {
        instances.push(*inst);
    }
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_lines,
    reason = "handles exact Retract and Bisect miter/bevel join geometry in f32"
)]
fn emit_stream_join32(
    instances: &mut InstanceBuf,
    work_inst: &mut Instance,
    st: StreamStroke32,
    prev: Seg32,
    cur: Seg32,
    end_flags: u8,
    sj: StreamJoin32,
) {
    let hw32 = st.hw;
    let ml2_f32 = st.ml2;
    let prev_is_open_start = (end_flags & 1) != 0;
    let is_open_end = (end_flags & 2) != 0;
    match sj {
        StreamJoin32::Retract {
            left_turn,
            cos_a,
            inner,
            ..
        } => {
            let sgn = if left_turn { -1.0_f32 } else { 1.0_f32 };
            let o0x = -prev.t[1] * sgn;
            let o0y = prev.t[0] * sgn;
            let o1x = -cur.t[1] * sgn;
            let o1y = cur.t[0] * sgn;
            let b0 = [o0x.mul_add(hw32, cur.a[0]), o0y.mul_add(hw32, cur.a[1])];
            let b1 = [o1x.mul_add(hw32, cur.a[0]), o1y.mul_add(hw32, cur.a[1])];
            if 2.0 > ml2_f32 * (1.0 + cos_a) {
                let verts = if left_turn {
                    [inner, b0, b1]
                } else {
                    [inner, b1, b0]
                };
                work_inst.shape = Shape {
                    half: verts[0],
                    aspect: verts[1][0],
                    exponent: verts[1][1],
                    radii: [verts[2][0], verts[2][1], 0.0, 0.0],
                };
                let x0 = verts[0][0].min(verts[1][0]).min(verts[2][0]);
                let y0 = verts[0][1].min(verts[1][1]).min(verts[2][1]);
                let x1 = verts[0][0].max(verts[1][0]).max(verts[2][0]);
                let y1 = verts[0][1].max(verts[1][1]).max(verts[2][1]);
                work_inst.bounds = [
                    (x0 - 1.5).floor(),
                    (y0 - 1.5).floor(),
                    (x1 + 1.5).ceil(),
                    (y1 + 1.5).ceil(),
                ];
                work_inst.uv[0] = 3.0;
                work_inst.uv[1] = 10.0;
            } else {
                let inv = hw32 / (1.0 + cos_a);
                let miter = [
                    (o0x + o1x).mul_add(inv, cur.a[0]),
                    (o0y + o1y).mul_add(inv, cur.a[1]),
                ];
                let verts = if left_turn {
                    [inner, b0, miter, b1]
                } else {
                    [inner, b1, miter, b0]
                };
                pack_quad32(work_inst, verts);
                let x0 = verts[0][0]
                    .min(verts[1][0])
                    .min(verts[2][0])
                    .min(verts[3][0]);
                let y0 = verts[0][1]
                    .min(verts[1][1])
                    .min(verts[2][1])
                    .min(verts[3][1]);
                let x1 = verts[0][0]
                    .max(verts[1][0])
                    .max(verts[2][0])
                    .max(verts[3][0]);
                let y1 = verts[0][1]
                    .max(verts[1][1])
                    .max(verts[2][1])
                    .max(verts[3][1]);
                work_inst.bounds = [
                    (x0 - 1.5).floor(),
                    (y0 - 1.5).floor(),
                    (x1 + 1.5).ceil(),
                    (y1 + 1.5).ceil(),
                ];
                work_inst.uv[0] = 4.0;
                work_inst.uv[1] = 18.0;
            }
            instances.push_ref(work_inst);
        }
        StreamJoin32::Bisect {
            left_turn,
            foldback,
            cos_a,
            u_cut,
        } => {
            let sgn = if left_turn { -1.0_f32 } else { 1.0_f32 };
            let o0x = -prev.t[1] * sgn;
            let o0y = prev.t[0] * sgn;
            let o1x = -cur.t[1] * sgn;
            let o1y = cur.t[0] * sgn;
            let sum = [cur.t[0] - prev.t[0], cur.t[1] - prev.t[1]];
            let sum_len = sum[0].hypot(sum[1]);
            let b_in = if sum_len > 1e-6 {
                let inv = sum_len.recip();
                [sum[0] * inv, sum[1] * inv]
            } else {
                [-prev.t[0], -prev.t[1]]
            };
            let cos_phi = ((-prev.t[0]).mul_add(b_in[0], (-prev.t[1]) * b_in[1])).max(1e-6);
            let pend_d = u_cut / cos_phi;
            let p_end = [
                b_in[0].mul_add(pend_d, cur.a[0]),
                b_in[1].mul_add(pend_d, cur.a[1]),
            ];
            let c0 = [
                prev.t[0].mul_add(-u_cut, cur.a[0]),
                prev.t[1].mul_add(-u_cut, cur.a[1]),
            ];
            let c1 = [
                cur.t[0].mul_add(u_cut, cur.a[0]),
                cur.t[1].mul_add(u_cut, cur.a[1]),
            ];
            let b0 = [o0x.mul_add(hw32, cur.a[0]), o0y.mul_add(hw32, cur.a[1])];
            let a0 = [o0x.mul_add(hw32, c0[0]), o0y.mul_add(hw32, c0[1])];
            let b1 = [o1x.mul_add(hw32, cur.a[0]), o1y.mul_add(hw32, cur.a[1])];
            let a1 = [o1x.mul_add(hw32, c1[0]), o1y.mul_add(hw32, c1[1])];
            let s_cap = (u_cut * 0.5).min(hw32.max(2.0));
            let js_d = s_cap / cos_phi;
            let js = [
                b_in[0].mul_add(js_d, cur.a[0]),
                b_in[1].mul_add(js_d, cur.a[1]),
            ];
            let b0s = [
                prev.t[0].mul_add(-s_cap, b0[0]),
                prev.t[1].mul_add(-s_cap, b0[1]),
            ];
            let b1s = [
                cur.t[0].mul_add(s_cap, b1[0]),
                cur.t[1].mul_add(s_cap, b1[1]),
            ];
            let prev_cut_hard = prev.len - u_cut > 1e-6
                || !prev_is_open_start
                || !matches!(st.start_cap, kurbo::Cap::Butt);
            let j_cut_hard =
                cur.len - u_cut > 1e-6 || !is_open_end || !matches!(st.end_cap, kurbo::Cap::Butt);
            let (v_prev, m_prev, v_j, m_j) = if left_turn {
                (
                    [a0, b0s, js, p_end],
                    (1 << 1) | (1 << 2) | (u16::from(prev_cut_hard) << 3),
                    [b1s, a1, p_end, js],
                    (u16::from(j_cut_hard) << 1) | (1 << 2) | (1 << 3),
                )
            } else {
                (
                    [b0s, a0, p_end, js],
                    (u16::from(prev_cut_hard) << 1) | (1 << 2) | (1 << 3),
                    [a1, b1s, js, p_end],
                    (1 << 1) | (1 << 2) | (u16::from(j_cut_hard) << 3),
                )
            };
            emit_oriented_quad32(instances, work_inst, st, v_prev, (m_prev, 0), (None, None));
            emit_oriented_quad32(instances, work_inst, st, v_j, (m_j, 0), (None, None));
            if foldback || 2.0 > ml2_f32 * (1.0 + cos_a) {
                let verts = if left_turn {
                    [js, b0s, b0, b1, b1s]
                } else {
                    [js, b1s, b1, b0, b0s]
                };
                pack_quad32(work_inst, [verts[0], verts[1], verts[2], verts[3]]);
                work_inst.inner.half = verts[4];
                let mut x0 = verts[0][0];
                let mut y0 = verts[0][1];
                let mut x1 = x0;
                let mut y1 = y0;
                for p in &verts[1..] {
                    x0 = x0.min(p[0]);
                    y0 = y0.min(p[1]);
                    x1 = x1.max(p[0]);
                    y1 = y1.max(p[1]);
                }
                work_inst.bounds = [
                    (x0 - 1.5).floor(),
                    (y0 - 1.5).floor(),
                    (x1 + 1.5).ceil(),
                    (y1 + 1.5).ceil(),
                ];
                work_inst.uv[0] = 5.0;
                work_inst.uv[1] = 34.0;
                instances.push_ref(work_inst);
                work_inst.inner = st.base_inner;
            } else {
                let inv = hw32 / (1.0 + cos_a);
                let miter = [
                    (o0x + o1x).mul_add(inv, cur.a[0]),
                    (o0y + o1y).mul_add(inv, cur.a[1]),
                ];
                let verts = if left_turn {
                    [js, b0s, miter, b1s]
                } else {
                    [js, b1s, miter, b0s]
                };
                pack_quad32(work_inst, verts);
                let x0 = verts[0][0]
                    .min(verts[1][0])
                    .min(verts[2][0])
                    .min(verts[3][0]);
                let y0 = verts[0][1]
                    .min(verts[1][1])
                    .min(verts[2][1])
                    .min(verts[3][1]);
                let x1 = verts[0][0]
                    .max(verts[1][0])
                    .max(verts[2][0])
                    .max(verts[3][0]);
                let y1 = verts[0][1]
                    .max(verts[1][1])
                    .max(verts[2][1])
                    .max(verts[3][1]);
                work_inst.bounds = [
                    (x0 - 1.5).floor(),
                    (y0 - 1.5).floor(),
                    (x1 + 1.5).ceil(),
                    (y1 + 1.5).ceil(),
                ];
                work_inst.uv[0] = 4.0;
                work_inst.uv[1] = 18.0;
                instances.push_ref(work_inst);
            }
        }
        StreamJoin32::Collinear | StreamJoin32::FusedMiter { .. } => {}
    }
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_lines,
    reason = "handles open caps, collinear, retract, and bisect endpoints for one segment in f32"
)]
fn emit_stream_general_seg32(
    instances: &mut InstanceBuf,
    work_inst: &mut Instance,
    st: StreamStroke32,
    ctx: StreamSegCtx32,
) -> (bool, bool) {
    let hw32 = st.hw;
    let cur = ctx.cur;
    let mut u_minus_lo = if ctx.is_open_start && matches!(st.start_cap, kurbo::Cap::Square) {
        -hw32
    } else {
        0.0_f32
    };
    let mut u_plus_lo = u_minus_lo;
    let mut u_minus_hi = cur.len
        + if ctx.is_open_end && matches!(st.end_cap, kurbo::Cap::Square) {
            hw32
        } else {
            0.0_f32
        };
    let mut u_plus_hi = u_minus_hi;
    let mut hard_mask = 0_u16;
    let mut start_bisected = false;
    let mut end_bisected = false;
    match ctx.s_join {
        Some(StreamJoin32::Collinear) => {
            hard_mask |= 1 << 3;
        }
        Some(StreamJoin32::FusedMiter {
            left_turn, d_in, ..
        }) => {
            hard_mask |= 1 << 3;
            if left_turn {
                u_minus_lo = -d_in;
                u_plus_lo = d_in;
            } else {
                u_minus_lo = d_in;
                u_plus_lo = -d_in;
            }
        }
        Some(StreamJoin32::Retract {
            left_turn, d_in, ..
        }) => {
            hard_mask |= 1 << 3;
            if left_turn {
                u_plus_lo += d_in;
            } else {
                u_minus_lo += d_in;
            }
        }
        Some(StreamJoin32::Bisect { u_cut, .. }) => {
            hard_mask |= 1 << 3;
            u_minus_lo = u_cut;
            u_plus_lo = u_cut;
            start_bisected = true;
        }
        None => {}
    }
    match ctx.e_join {
        Some(StreamJoin32::Collinear) => {
            hard_mask |= 1 << 1;
        }
        Some(StreamJoin32::FusedMiter {
            left_turn, d_in, ..
        }) => {
            hard_mask |= 1 << 1;
            if left_turn {
                u_minus_hi = cur.len + d_in;
                u_plus_hi = cur.len - d_in;
            } else {
                u_minus_hi = cur.len - d_in;
                u_plus_hi = cur.len + d_in;
            }
        }
        Some(StreamJoin32::Retract {
            left_turn, d_in, ..
        }) => {
            hard_mask |= 1 << 1;
            if left_turn {
                u_plus_hi -= d_in;
            } else {
                u_minus_hi -= d_in;
            }
        }
        Some(StreamJoin32::Bisect { u_cut, .. }) => {
            hard_mask |= 1 << 1;
            u_minus_hi = cur.len - u_cut;
            u_plus_hi = cur.len - u_cut;
            end_bisected = true;
        }
        None => {}
    }
    let nx = -cur.t[1];
    let ny = cur.t[0];
    let mut verts = [
        [
            nx.mul_add(-hw32, cur.t[0].mul_add(u_minus_lo, cur.a[0])),
            ny.mul_add(-hw32, cur.t[1].mul_add(u_minus_lo, cur.a[1])),
        ],
        [
            nx.mul_add(-hw32, cur.t[0].mul_add(u_minus_hi, cur.a[0])),
            ny.mul_add(-hw32, cur.t[1].mul_add(u_minus_hi, cur.a[1])),
        ],
        [
            nx.mul_add(hw32, cur.t[0].mul_add(u_plus_hi, cur.a[0])),
            ny.mul_add(hw32, cur.t[1].mul_add(u_plus_hi, cur.a[1])),
        ],
        [
            nx.mul_add(hw32, cur.t[0].mul_add(u_plus_lo, cur.a[0])),
            ny.mul_add(hw32, cur.t[1].mul_add(u_plus_lo, cur.a[1])),
        ],
    ];
    match ctx.s_join {
        Some(StreamJoin32::Collinear) => {
            if let Some(prev) = ctx.prev {
                let pnx = -prev.t[1];
                let pny = prev.t[0];
                verts[0] = [pnx.mul_add(-hw32, prev.b[0]), pny.mul_add(-hw32, prev.b[1])];
                verts[3] = [pnx.mul_add(hw32, prev.b[0]), pny.mul_add(hw32, prev.b[1])];
            }
        }
        Some(StreamJoin32::FusedMiter {
            left_turn,
            inner,
            miter,
            ..
        }) => {
            if left_turn {
                verts[0] = miter;
                verts[3] = inner;
            } else {
                verts[0] = inner;
                verts[3] = miter;
            }
        }
        Some(StreamJoin32::Retract {
            left_turn, inner, ..
        }) => {
            if left_turn {
                verts[3] = inner;
            } else {
                verts[0] = inner;
            }
        }
        _ => {}
    }
    match ctx.e_join {
        Some(StreamJoin32::FusedMiter {
            left_turn,
            inner,
            miter,
            ..
        }) => {
            if left_turn {
                verts[1] = miter;
                verts[2] = inner;
            } else {
                verts[1] = inner;
                verts[2] = miter;
            }
        }
        Some(StreamJoin32::Retract {
            left_turn, inner, ..
        }) => {
            if left_turn {
                verts[2] = inner;
            } else {
                verts[1] = inner;
            }
        }
        _ => {}
    }
    if u_minus_hi - u_minus_lo > 1e-6 && u_plus_hi - u_plus_lo > 1e-6 {
        let fuse_start =
            ctx.is_open_start && matches!(st.start_cap, kurbo::Cap::Round) && !start_bisected;
        let fuse_end = ctx.is_open_end && matches!(st.end_cap, kurbo::Cap::Round) && !end_bisected;
        let mut u_lo = (u_plus_lo - u_minus_lo).min(0.0);
        let mut u_hi = u_minus_hi.max(u_plus_hi) - u_minus_lo;
        let mut cap_flags = 0_u16;
        if fuse_start {
            hard_mask |= 1 << 3;
            cap_flags |= 2048;
            u_lo -= hw32;
        }
        if fuse_end {
            hard_mask |= 1 << 1;
            cap_flags |= 4096;
            u_hi += hw32;
        }
        pack_quad32(work_inst, verts);
        work_inst.bounds = [u_lo - 1.5, -1.5, u_hi + 1.5, 2.0_f32.mul_add(hw32, 1.5)];
        work_inst.uv[0] = 4.0;
        work_inst.uv[1] = f32::from((hard_mask << 1) | 512 | cap_flags);
        if fuse_start || fuse_end {
            work_inst.inner = Shape {
                half: if fuse_start { cur.a } else { [0.0, 0.0] },
                aspect: hw32,
                exponent: 0.0,
                radii: [
                    if fuse_end { cur.b[0] } else { 0.0 },
                    if fuse_end { cur.b[1] } else { 0.0 },
                    0.0,
                    0.0,
                ],
            };
            instances.push_ref(work_inst);
            work_inst.inner = st.base_inner;
        } else {
            instances.push_ref(work_inst);
        }
        return (fuse_start, fuse_end);
    }
    (false, false)
}

#[inline]
#[expect(
    clippy::suboptimal_flops,
    reason = "mul_add calls libm fmaf on baseline x86-64 without +fma"
)]
fn emit_stream_one_seg32(
    instances: &mut InstanceBuf,
    work_inst: &mut Instance,
    st: StreamStroke32,
    ctx: StreamSegCtx32,
    cull_rect: Option<[f32; 4]>,
    prev_is_open_start: bool,
) -> (bool, bool) {
    let cur_offscreen = seg32_outside(ctx.cur, cull_rect);
    if let (Some(prev), Some(sj @ (StreamJoin32::Retract { .. } | StreamJoin32::Bisect { .. }))) =
        (ctx.prev, ctx.s_join)
        && (!cur_offscreen || !seg32_outside(prev, cull_rect))
    {
        let end_flags = u8::from(prev_is_open_start) | (u8::from(ctx.is_open_end) << 1);
        emit_stream_join32(instances, work_inst, st, prev, ctx.cur, end_flags, sj);
    }
    if cur_offscreen {
        return (false, false);
    }
    if let (
        Some(StreamJoin32::FusedMiter {
            left_turn: s_left,
            d_in: s_din,
            inner: s_inner,
            miter: s_miter,
        }),
        Some(StreamJoin32::FusedMiter {
            left_turn: e_left,
            d_in: e_din,
            inner: e_inner,
            miter: e_miter,
        }),
    ) = (ctx.s_join, ctx.e_join)
    {
        let (v0, v3, v0_u, u_lo) = if s_left {
            (s_miter, s_inner, -s_din, 0.0_f32)
        } else {
            (s_inner, s_miter, s_din, -2.0 * s_din)
        };
        let (v1, v2, v1_u) = if e_left {
            (e_miter, e_inner, ctx.cur.len + e_din)
        } else {
            (e_inner, e_miter, ctx.cur.len - e_din)
        };
        if v1_u - v0_u > 1e-6 {
            let u_hi = ctx.cur.len + e_din - v0_u;
            work_inst.bounds = [u_lo - 1.5, -1.5, u_hi + 1.5, 2.0 * st.hw + 1.5];
            work_inst.uv[0] = 4.0;
            work_inst.uv[1] = 532.0;
            pack_quad32(work_inst, [v0, v1, v2, v3]);
            instances.push_ref(work_inst);
        }
        return (false, false);
    }
    emit_stream_general_seg32(instances, work_inst, st, ctx)
}

#[cold]
#[inline(never)]
fn emit_stream_round_cap32(
    instances: &mut InstanceBuf,
    work_inst: &mut Instance,
    hw32: f32,
    seg: Seg32,
    is_end: bool,
) {
    let c = if is_end { seg.b } else { seg.a };
    let nx = -seg.t[1];
    let ny = seg.t[0];
    let pad = hw32 + 1.5;
    let sgn = if is_end { 1.0_f32 } else { -1.0_f32 };
    work_inst.shape = Shape {
        half: c,
        aspect: hw32,
        exponent: 0.0,
        radii: [
            nx.mul_add(sgn * hw32, c[0]),
            ny.mul_add(sgn * hw32, c[1]),
            nx.mul_add(-sgn * hw32, c[0]),
            ny.mul_add(-sgn * hw32, c[1]),
        ],
    };
    work_inst.bounds = [
        (c[0] - pad).floor(),
        (c[1] - pad).floor(),
        (c[0] + pad).ceil(),
        (c[1] + pad).ceil(),
    ];
    work_inst.uv[0] = 1.0;
    work_inst.uv[1] = 0.0;
    instances.push_ref(work_inst);
}

#[inline]
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::suboptimal_flops,
    reason = "single-pass zero-alloc f32 streaming polyline emitter; avoiding libm fmaf on baseline x86-64"
)]
fn emit_streaming_opaque_polyline_into(
    elements: &[PathEl],
    stroke: &kurbo::Stroke,
    coeffs: [f64; 6],
    axis_aligned: bool,
    scale: f64,
    visible_rect: Option<Rect>,
    template: &Instance,
    instances: &mut InstanceBuf,
) -> Option<[f32; 4]> {
    if !stroke.dash_pattern.is_empty()
        || !matches!(stroke.join, kurbo::Join::Miter)
        || elements.len() < 2
        || matches!(elements.last(), Some(PathEl::ClosePath))
    {
        return None;
    }
    let hw = stroke.width * 0.5;
    if !hw.is_finite() || hw <= 0.0 || !stroke.miter_limit.is_finite() || stroke.miter_limit < 0.0 {
        return None;
    }
    let dev_hw = hw * scale;
    if !dev_hw.is_finite() || dev_hw <= 0.0 || dev_hw >= 16.0 {
        return None;
    }
    let &PathEl::MoveTo(first_pt) = elements.first()? else {
        return None;
    };
    let [m0, m1, m2, m3, m4, m5] = coeffs;
    let map_pt = |p: Point| -> [f32; 2] {
        if axis_aligned {
            [f32_f64(m0 * p.x + m4), f32_f64(m3 * p.y + m5)]
        } else {
            [
                f32_f64(m0 * p.x + m2 * p.y + m4),
                f32_f64(m1 * p.x + m3 * p.y + m5),
            ]
        }
    };
    let first_dp = map_pt(first_pt);
    if !first_dp[0].is_finite() || !first_dp[1].is_finite() {
        return None;
    }
    let max_segs = elements.len() - 1;
    if instances.len() + max_segs * 4 + 2 > MAX_PASS_INSTANCES {
        return None;
    }
    let hw32 = f32_f64(dev_hw);
    let ml2_f32 = f32_f64(stroke.miter_limit * stroke.miter_limit);
    let can_fuse_miter = stroke.miter_limit >= 1.0;
    let start_round = matches!(stroke.start_cap, kurbo::Cap::Round);
    let end_round = matches!(stroke.end_cap, kurbo::Cap::Round);
    let cull_pad = dev_hw * stroke.miter_limit.max(std::f64::consts::SQRT_2);
    let pad32 = f32_f64(cull_pad + 1.5);
    let st = StreamStroke32 {
        hw: hw32,
        ml2: ml2_f32,
        start_cap: stroke.start_cap,
        end_cap: stroke.end_cap,
        base_inner: template.inner,
    };

    let cull_rect = visible_rect.map(|vis| {
        let r = vis.inflate(cull_pad + 1.5, cull_pad + 1.5);
        [f32_f64(r.x0), f32_f64(r.y0), f32_f64(r.x1), f32_f64(r.y1)]
    });
    let first_inst = instances.len();
    let mut work_inst = *template;
    let mut prev_pt = first_dp;
    let mut min_x = first_dp[0];
    let mut min_y = first_dp[1];
    let mut max_x = first_dp[0];
    let mut max_y = first_dp[1];
    let mut first_seg: Option<Seg32> = None;
    let mut prev_seg: Option<Seg32> = None;
    let mut cur_seg: Option<Seg32> = None;
    let mut seg_idx = 0_usize;
    let mut start_join: Option<StreamJoin32> = None;
    let mut emitted_start_cap = !start_round;
    let mut emitted_end_cap = !end_round;
    if max_segs >= 4 {
        instances.reserve_hint(max_segs + (max_segs >> 2) + 4);
    }
    let last_el_idx = elements.len() - 1;
    for (el_offset, &el) in elements[1..].iter().enumerate() {
        let PathEl::LineTo(p) = el else {
            instances.truncate(first_inst);
            return None;
        };
        let dp = map_pt(p);
        let abx = dp[0] - prev_pt[0];
        let aby = dp[1] - prev_pt[1];
        let len2 = abx * abx + aby * aby;
        if len2 <= 1e-8 || !len2.is_finite() {
            if !dp[0].is_finite() || !dp[1].is_finite() || !len2.is_finite() {
                instances.truncate(first_inst);
                return None;
            }
            continue;
        }
        let len = len2.sqrt();
        let inv = len.recip();
        let next = Seg32 {
            a: prev_pt,
            b: dp,
            t: [abx * inv, aby * inv],
            len,
        };
        prev_pt = dp;
        min_x = min_x.min(dp[0]);
        min_y = min_y.min(dp[1]);
        max_x = max_x.max(dp[0]);
        max_y = max_y.max(dp[1]);
        if let Some(cur) = cur_seg {
            let end_join = Some(classify_stream_join32(
                cur,
                seg_idx == 0,
                next,
                el_offset + 1 == last_el_idx,
                hw32,
                can_fuse_miter,
                ml2_f32,
            ));
            let (fs, fe) = emit_stream_one_seg32(
                instances,
                &mut work_inst,
                st,
                StreamSegCtx32 {
                    prev: prev_seg,
                    cur,
                    s_join: start_join,
                    e_join: end_join,
                    is_open_start: seg_idx == 0,
                    is_open_end: false,
                },
                cull_rect,
                seg_idx == 1,
            );
            emitted_start_cap |= fs;
            emitted_end_cap |= fe;
            prev_seg = Some(cur);
            cur_seg = Some(next);
            start_join = end_join;
            seg_idx += 1;
        } else {
            first_seg = Some(next);
            cur_seg = Some(next);
        }
    }
    let Some(last) = cur_seg else {
        instances.truncate(first_inst);
        return None;
    };
    let (fs, fe) = emit_stream_one_seg32(
        instances,
        &mut work_inst,
        st,
        StreamSegCtx32 {
            prev: prev_seg,
            cur: last,
            s_join: start_join,
            e_join: None,
            is_open_start: seg_idx == 0,
            is_open_end: true,
        },
        cull_rect,
        seg_idx == 1,
    );
    emitted_start_cap |= fs;
    emitted_end_cap |= fe;
    if !emitted_start_cap
        && let Some(fs) = first_seg
        && !seg32_outside(fs, cull_rect)
    {
        emit_stream_round_cap32(instances, &mut work_inst, hw32, fs, false);
    }
    if !emitted_end_cap && !seg32_outside(last, cull_rect) {
        emit_stream_round_cap32(instances, &mut work_inst, hw32, last, true);
    }
    Some([
        (min_x - pad32).floor(),
        (min_y - pad32).floor(),
        (max_x + pad32).ceil(),
        (max_y + pad32).ceil(),
    ])
}

#[inline]
const fn stream_cap_tag(cap: kurbo::Cap) -> u8 {
    match cap {
        kurbo::Cap::Butt => 0,
        kurbo::Cap::Round => 1,
        kurbo::Cap::Square => 2,
    }
}

#[inline]
fn stream_polyline_key(elements: &[PathEl], stroke: &kurbo::Stroke) -> Option<StreamPolylineKey> {
    let mut h = FxHasher::default();
    let len = elements.len();
    for idx in [0, len >> 2, len >> 1, (len * 3) >> 2, len - 1] {
        let p = match elements[idx] {
            PathEl::MoveTo(p) if idx == 0 => p,
            PathEl::LineTo(p) if idx > 0 => p,
            _ => return None,
        };
        p.x.to_bits().hash(&mut h);
        p.y.to_bits().hash(&mut h);
    }
    Some(StreamPolylineKey {
        len,
        width_bits: stroke.width.to_bits(),
        miter_limit_bits: stroke.miter_limit.to_bits(),
        start_cap: stream_cap_tag(stroke.start_cap),
        end_cap: stream_cap_tag(stroke.end_cap),
        quick_hash: h.finish(),
    })
}

#[inline]
fn elements_match_polyline(elements: &[PathEl], points: &[[f64; 2]]) -> bool {
    if elements.len() != points.len() || elements.is_empty() {
        return false;
    }
    match elements[0] {
        PathEl::MoveTo(p)
            if p.x.to_bits() == points[0][0].to_bits()
                && p.y.to_bits() == points[0][1].to_bits() => {}
        _ => return false,
    }
    for (el, pt) in elements[1..].iter().zip(&points[1..]) {
        match *el {
            PathEl::LineTo(p)
                if p.x.to_bits() == pt[0].to_bits() && p.y.to_bits() == pt[1].to_bits() => {}
            _ => return false,
        }
    }
    true
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::suboptimal_flops,
    reason = "uv[0] is in {1,3,4,5}, uv[1] holds u16 bit flags, extra index fits u32, and avoid libm fmaf"
)]
fn build_cached_stream_polyline(
    elements: &Arc<[PathEl]>,
    stroke: &kurbo::Stroke,
    key: StreamPolylineKey,
    template: &Instance,
    built_scale: [f32; 3],
) -> Option<CachedStreamPolyline> {
    let [sx, sy, sf] = built_scale;
    let mut points = Vec::with_capacity(elements.len());
    let &PathEl::MoveTo(first) = elements.first()? else {
        return None;
    };
    if !first.x.is_finite() || !first.y.is_finite() {
        return None;
    }
    let mut min_x = f32_f64(first.x);
    let mut min_y = f32_f64(first.y);
    let mut max_x = min_x;
    let mut max_y = min_y;
    points.push([first.x, first.y]);
    for &el in &elements[1..] {
        let PathEl::LineTo(p) = el else {
            return None;
        };
        if !p.x.is_finite() || !p.y.is_finite() {
            return None;
        }
        let px = f32_f64(p.x);
        let py = f32_f64(p.y);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
        points.push([p.x, p.y]);
    }
    let mut local_insts = InstanceBuf::with_capacity(elements.len() + (elements.len() >> 2) + 4);
    emit_streaming_opaque_polyline_into(
        elements,
        stroke,
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        true,
        1.0,
        None,
        template,
        &mut local_insts,
    )?;
    let mut pieces = Vec::with_capacity(local_insts.len());
    let mut extras = Vec::new();
    for inst in &local_insts {
        let n = inst.uv[0] as u8;
        let flags = inst.uv[1] as u16;
        match n {
            4 if (flags & 512) != 0 => {
                let (has_extra, extra) = if (flags & (2048 | 4096)) != 0 {
                    let idx = u32::try_from(extras.len()).ok()?;
                    extras.push([
                        inst.inner.half[0],
                        inst.inner.half[1],
                        inst.inner.radii[0],
                        inst.inner.radii[1],
                    ]);
                    (1, idx)
                } else {
                    (0, 0)
                };
                pieces.push(CachedPolylinePiece {
                    v: [
                        inst.shape.half[0] * sx,
                        inst.shape.half[1] * sy,
                        inst.shape.aspect * sx,
                        inst.shape.exponent * sy,
                        inst.shape.radii[0] * sx,
                        inst.shape.radii[1] * sy,
                        inst.shape.radii[2] * sx,
                        inst.shape.radii[3] * sy,
                    ],
                    ob: [
                        (inst.bounds[0] + 1.5) * sf - 1.5,
                        (inst.bounds[1] + 1.5) * sf - 1.5,
                        (inst.bounds[2] - 1.5) * sf + 1.5,
                        (inst.bounds[3] - 1.5) * sf + 1.5,
                    ],
                    flags,
                    kind: CACHED_ORIENTED_QUAD,
                    has_extra,
                    extra,
                });
            }
            4 => {
                let v = [
                    inst.shape.half[0] * sx,
                    inst.shape.half[1] * sy,
                    inst.shape.aspect * sx,
                    inst.shape.exponent * sy,
                    inst.shape.radii[0] * sx,
                    inst.shape.radii[1] * sy,
                    inst.shape.radii[2] * sx,
                    inst.shape.radii[3] * sy,
                ];
                let bx0 = v[0].min(v[2]).min(v[4]).min(v[6]);
                let by0 = v[1].min(v[3]).min(v[5]).min(v[7]);
                let bx1 = v[0].max(v[2]).max(v[4]).max(v[6]);
                let by1 = v[1].max(v[3]).max(v[5]).max(v[7]);
                pieces.push(CachedPolylinePiece {
                    v,
                    ob: [bx0 - 1.5, by0 - 1.5, bx1 + 1.5, by1 + 1.5],
                    flags,
                    kind: CACHED_BBOX_QUAD,
                    has_extra: 0,
                    extra: 0,
                });
            }
            3 => {
                let v = [
                    inst.shape.half[0] * sx,
                    inst.shape.half[1] * sy,
                    inst.shape.aspect * sx,
                    inst.shape.exponent * sy,
                    inst.shape.radii[0] * sx,
                    inst.shape.radii[1] * sy,
                    0.0,
                    0.0,
                ];
                let bx0 = v[0].min(v[2]).min(v[4]);
                let by0 = v[1].min(v[3]).min(v[5]);
                let bx1 = v[0].max(v[2]).max(v[4]);
                let by1 = v[1].max(v[3]).max(v[5]);
                pieces.push(CachedPolylinePiece {
                    v,
                    ob: [bx0 - 1.5, by0 - 1.5, bx1 + 1.5, by1 + 1.5],
                    flags,
                    kind: CACHED_BBOX_TRI,
                    has_extra: 0,
                    extra: 0,
                });
            }
            5 => {
                let idx = u32::try_from(extras.len()).ok()?;
                extras.push([inst.inner.half[0], inst.inner.half[1], 0.0, 0.0]);
                pieces.push(CachedPolylinePiece {
                    v: [
                        inst.shape.half[0] * sx,
                        inst.shape.half[1] * sy,
                        inst.shape.aspect * sx,
                        inst.shape.exponent * sy,
                        inst.shape.radii[0] * sx,
                        inst.shape.radii[1] * sy,
                        inst.shape.radii[2] * sx,
                        inst.shape.radii[3] * sy,
                    ],
                    ob: [0.0; 4],
                    flags,
                    kind: CACHED_BBOX_PENT,
                    has_extra: 1,
                    extra: idx,
                });
            }
            1 => pieces.push(CachedPolylinePiece {
                v: [
                    inst.shape.half[0] * sx,
                    inst.shape.half[1] * sy,
                    inst.shape.radii[0] * sx,
                    inst.shape.radii[1] * sy,
                    inst.shape.radii[2] * sx,
                    inst.shape.radii[3] * sy,
                    0.0,
                    0.0,
                ],
                ob: [0.0; 4],
                flags,
                kind: CACHED_ROUND_CAP,
                has_extra: 0,
                extra: 0,
            }),
            _ => return None,
        }
    }
    Some(CachedStreamPolyline {
        key,
        source: Arc::downgrade(elements),
        points,
        local_bounds: [min_x, min_y, max_x, max_y],
        hw_local: f32_f64(stroke.width * 0.5),
        built_sx: sx,
        built_sy: sy,
        built_sf: sf,
        pieces,
        extras,
        used: true,
    })
}

#[inline]
fn quad_culled(v: &[f32; 8], [cx0, cy0, cx1, cy1]: [f32; 4]) -> bool {
    (v[0] < cx0 && v[2] < cx0 && v[4] < cx0 && v[6] < cx0)
        || (v[0] > cx1 && v[2] > cx1 && v[4] > cx1 && v[6] > cx1)
        || (v[1] < cy0 && v[3] < cy0 && v[5] < cy0 && v[7] < cy0)
        || (v[1] > cy1 && v[3] > cy1 && v[5] > cy1 && v[7] > cy1)
}

#[inline]
fn ob_culled(ob: &[f32; 4], [cx0, cy0, cx1, cy1]: [f32; 4]) -> bool {
    ob[2] < cx0 || ob[0] > cx1 || ob[3] < cy0 || ob[1] > cy1
}

#[inline]
fn count_surviving_cached_pieces(
    pieces: &[CachedPolylinePiece],
    positive_bbox: bool,
    cull: [f32; 4],
) -> usize {
    let mut surviving = 0_usize;
    for p in pieces {
        let culled = match p.kind {
            CACHED_ORIENTED_QUAD if p.has_extra == 0 => quad_culled(&p.v, cull),
            CACHED_BBOX_TRI | CACHED_BBOX_QUAD if positive_bbox => ob_culled(&p.ob, cull),
            _ => false,
        };
        surviving += usize::from(!culled);
    }
    surviving
}

/// Similarity-invariant cached emission for streaming opaque miter polylines.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::suboptimal_flops,
    reason = "similarity-transform projection of cached local KIND_CONVEX pieces without libm fmaf"
)]
fn emit_cached_stream_polyline(
    elements: &Arc<[PathEl]>,
    stroke: &kurbo::Stroke,
    coeffs: [f64; 6],
    axis_aligned: bool,
    scale: f64,
    visible_rect: Option<Rect>,
    template: &Instance,
    instances: &mut InstanceBuf,
    cache: &mut Vec<CachedStreamPolyline>,
) -> Option<[f32; 4]> {
    let key = stream_polyline_key(elements, stroke)?;
    let [m0, m1, m2, m3, m4, m5] = coeffs;
    let m0f = f32_f64(m0);
    let m1f = f32_f64(m1);
    let m2f = f32_f64(m2);
    let m3f = f32_f64(m3);
    let m4f = f32_f64(m4);
    let m5f = f32_f64(m5);
    let sf = f32_f64(scale);
    let src_ptr = Arc::as_ptr(elements);
    let entry_idx = if let Some(idx) = cache.iter().position(|e| {
        e.key == key
            && ((e.source.strong_count() > 0 && std::ptr::eq(e.source.as_ptr(), src_ptr))
                || elements_match_polyline(elements, &e.points))
    }) {
        cache[idx].used = true;
        idx
    } else {
        let init_scale = if axis_aligned && m0f != 0.0 && m3f != 0.0 {
            [m0f, m3f, sf]
        } else {
            [1.0, 1.0, 1.0]
        };
        let built = build_cached_stream_polyline(elements, stroke, key, template, init_scale)?;
        if cache.len() >= MAX_CACHED_STREAM_POLYLINES {
            if let Some(evict) = cache.iter().position(|e| !e.used) {
                cache[evict] = built;
                evict
            } else {
                cache.remove(0);
                cache.push(built);
                cache.len() - 1
            }
        } else {
            cache.push(built);
            cache.len() - 1
        }
    };
    let entry = &cache[entry_idx];
    if instances.len() + entry.pieces.len() > MAX_PASS_INSTANCES {
        return None;
    }
    let hw_dev = entry.hw_local * sf;
    let pad32 = f32_f64(f64::from(hw_dev) * stroke.miter_limit.max(std::f64::consts::SQRT_2) + 1.5);
    let [lx0, ly0, lx1, ly1] = entry.local_bounds;
    let (dx0, dy0, dx1, dy1) = if axis_aligned {
        let ax0 = lx0 * m0f + m4f;
        let ax1 = lx1 * m0f + m4f;
        let ay0 = ly0 * m3f + m5f;
        let ay1 = ly1 * m3f + m5f;
        (ax0.min(ax1), ay0.min(ay1), ax0.max(ax1), ay0.max(ay1))
    } else {
        let corners = [
            [lx0 * m0f + ly0 * m2f + m4f, lx0 * m1f + ly0 * m3f + m5f],
            [lx1 * m0f + ly0 * m2f + m4f, lx1 * m1f + ly0 * m3f + m5f],
            [lx0 * m0f + ly1 * m2f + m4f, lx0 * m1f + ly1 * m3f + m5f],
            [lx1 * m0f + ly1 * m2f + m4f, lx1 * m1f + ly1 * m3f + m5f],
        ];
        (
            corners[0][0]
                .min(corners[1][0])
                .min(corners[2][0])
                .min(corners[3][0]),
            corners[0][1]
                .min(corners[1][1])
                .min(corners[2][1])
                .min(corners[3][1]),
            corners[0][0]
                .max(corners[1][0])
                .max(corners[2][0])
                .max(corners[3][0]),
            corners[0][1]
                .max(corners[1][1])
                .max(corners[2][1])
                .max(corners[3][1]),
        )
    };
    let bounds = [
        (dx0 - pad32).floor(),
        (dy0 - pad32).floor(),
        (dx1 + pad32).ceil(),
        (dy1 + pad32).ceil(),
    ];
    let cull_rect = if let Some(vis) = visible_rect {
        let vx0 = f32_f64(vis.x0);
        let vy0 = f32_f64(vis.y0);
        let vx1 = f32_f64(vis.x1);
        let vy1 = f32_f64(vis.y1);
        if bounds[2] <= vx0 || bounds[0] >= vx1 || bounds[3] <= vy0 || bounds[1] >= vy1 {
            return Some(bounds);
        }
        if bounds[0] >= vx0 && bounds[1] >= vy0 && bounds[2] <= vx1 && bounds[3] <= vy1 {
            None
        } else {
            Some([vx0 - 2.0, vy0 - 2.0, vx1 + 2.0, vy1 + 2.0])
        }
    } else {
        None
    };

    let n_pieces = entry.pieces.len();
    let first = instances.len();
    let want_first = instances.is_capturing_first();
    let recip_x = 1.0 / entry.built_sx;
    let recip_y = 1.0 / entry.built_sy;
    let rsf = sf / entry.built_sf;
    let exact_scale = axis_aligned
        && m0f.to_bits() == entry.built_sx.to_bits()
        && m3f.to_bits() == entry.built_sy.to_bits()
        && sf.to_bits() == entry.built_sf.to_bits();
    let scaled_axis_aligned =
        !exact_scale && axis_aligned && (cull_rect.is_none() || (m0f != 0.0 && m3f != 0.0));
    let shifted_cull = exact_scale
        .then_some(cull_rect)
        .flatten()
        .map(|[cx0, cy0, cx1, cy1]| [cx0 - m4f, cy0 - m5f, cx1 - m4f, cy1 - m5f]);
    let (rx, ry, positive_scale, scaled_cull) = if scaled_axis_aligned {
        let rx = m0f * recip_x;
        let ry = m3f * recip_y;
        let positive_scale = rx > 0.0 && ry > 0.0;
        let scaled_cull = cull_rect.map(|[cx0, cy0, cx1, cy1]| {
            let irx = 1.0 / rx;
            let iry = 1.0 / ry;
            let lx0 = (cx0 - m4f) * irx;
            let lx1 = (cx1 - m4f) * irx;
            let ly0 = (cy0 - m5f) * iry;
            let ly1 = (cy1 - m5f) * iry;
            [lx0.min(lx1), ly0.min(ly1), lx0.max(lx1), ly0.max(ly1)]
        });
        (rx, ry, positive_scale, scaled_cull)
    } else {
        (0.0, 0.0, false, None)
    };
    let reserve_count = if instances.remaining_capacity() < n_pieces {
        match (shifted_cull, scaled_cull) {
            (Some(cull), _) => count_surviving_cached_pieces(&entry.pieces, true, cull),
            (None, Some(cull)) => {
                count_surviving_cached_pieces(&entry.pieces, positive_scale, cull)
            }
            (None, None) => n_pieces,
        }
    } else {
        n_pieces
    };
    if reserve_count == 0 {
        return Some(bounds);
    }
    instances.reserve(reserve_count);
    let spare = &mut instances.spare_capacity_mut()[..reserve_count];
    let mut work = *template;
    let base_inner = template.inner;
    let mut out_n = 0_usize;
    let mut first_written: Option<Instance> = None;

    let map_local = |x: f32, y: f32| -> [f32; 2] {
        if axis_aligned {
            [x * m0f + m4f, y * m3f + m5f]
        } else {
            [x * m0f + y * m2f + m4f, x * m1f + y * m3f + m5f]
        }
    };
    let map_scaled = |sx: f32, sy: f32| -> [f32; 2] { map_local(sx * recip_x, sy * recip_y) };

    if exact_scale {
        // Zero-multiply translation fast path: vertices and bounds are already
        // pre-scaled at `(built_sx, built_sy, built_sf)`.
        #[cfg(target_arch = "aarch64")]
        let simd_done = if shifted_cull.is_none() {
            use std::arch::aarch64::{
                float32x4_t, vaddq_f32, vcombine_f32, vdup_n_f32, vget_high_f32, vget_low_f32,
                vld1q_f32, vrndmq_f32, vrndpq_f32, vsetq_lane_f32, vst1q_f32,
            };
            const {
                assert!(std::mem::size_of::<Instance>() == 176);
                assert!(std::mem::offset_of!(Instance, affine) == 0);
                assert!(std::mem::offset_of!(Instance, bounds) == 32);
                assert!(std::mem::offset_of!(Instance, shape) == 48);
                assert!(std::mem::offset_of!(Instance, inner) == 80);
                assert!(std::mem::offset_of!(Instance, color) == 112);
                assert!(std::mem::offset_of!(Instance, uv) == 128);
                assert!(std::mem::offset_of!(Instance, params) == 144);
                assert!(std::mem::offset_of!(Instance, meta) == 160);
            }
            let o_xy = [m4f, m5f, m4f, m5f];
            // SAFETY: `aarch64` NEON is always available, every array has 4 `f32`s,
            // and `Instance` layout is 11 × 16 bytes verified above.
            unsafe {
                let tmpl_f32 = std::ptr::from_ref(&work).cast::<f32>();
                let v_aff0 = vld1q_f32(tmpl_f32);
                let v_aff1 = vld1q_f32(tmpl_f32.add(4));
                let v_inn0 = vld1q_f32(tmpl_f32.add(20));
                let v_inn1 = vld1q_f32(tmpl_f32.add(24));
                let v_color = vld1q_f32(tmpl_f32.add(28));
                let v_uv_base = vld1q_f32(tmpl_f32.add(32));
                let v_uv3 = vsetq_lane_f32::<0>(3.0, v_uv_base);
                let v_uv4 = vsetq_lane_f32::<0>(4.0, v_uv_base);
                let v_params = vld1q_f32(tmpl_f32.add(36));
                let v_meta = vld1q_f32(tmpl_f32.add(40));
                let offset_xy = vld1q_f32(o_xy.as_ptr());
                let zero2 = vdup_n_f32(0.0);
                let write_inst = |dst: *mut f32,
                                  vb: float32x4_t,
                                  vs0: float32x4_t,
                                  vs1: float32x4_t,
                                  vuv: float32x4_t| {
                    vst1q_f32(dst, v_aff0);
                    vst1q_f32(dst.add(4), v_aff1);
                    vst1q_f32(dst.add(8), vb);
                    vst1q_f32(dst.add(12), vs0);
                    vst1q_f32(dst.add(16), vs1);
                    vst1q_f32(dst.add(20), v_inn0);
                    vst1q_f32(dst.add(24), v_inn1);
                    vst1q_f32(dst.add(28), v_color);
                    vst1q_f32(dst.add(32), vuv);
                    vst1q_f32(dst.add(36), v_params);
                    vst1q_f32(dst.add(40), v_meta);
                };
                for p in &entry.pieces {
                    match p.kind {
                        CACHED_ORIENTED_QUAD if p.has_extra == 0 => {
                            let q0 = vaddq_f32(vld1q_f32(p.v.as_ptr()), offset_xy);
                            let q1 = vaddq_f32(vld1q_f32(p.v.as_ptr().add(4)), offset_xy);
                            let qb = vld1q_f32(p.ob.as_ptr());
                            let vuv = vsetq_lane_f32::<1>(f32::from(p.flags), v_uv4);
                            let dst = spare.as_mut_ptr().add(out_n).cast::<f32>();
                            write_inst(dst, qb, q0, q1, vuv);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_inst(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    vuv,
                                );
                                first_written = Some(first_inst);
                            }
                            out_n += 1;
                        }
                        CACHED_BBOX_TRI => {
                            let q0 = vaddq_f32(vld1q_f32(p.v.as_ptr()), offset_xy);
                            let q1 = vcombine_f32(
                                vget_low_f32(vaddq_f32(vld1q_f32(p.v.as_ptr().add(4)), offset_xy)),
                                zero2,
                            );
                            let b = vaddq_f32(vld1q_f32(p.ob.as_ptr()), offset_xy);
                            let qb = vcombine_f32(
                                vget_low_f32(vrndmq_f32(b)),
                                vget_high_f32(vrndpq_f32(b)),
                            );
                            let vuv = vsetq_lane_f32::<1>(f32::from(p.flags), v_uv3);
                            let dst = spare.as_mut_ptr().add(out_n).cast::<f32>();
                            write_inst(dst, qb, q0, q1, vuv);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_inst(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    vuv,
                                );
                                first_written = Some(first_inst);
                            }
                            out_n += 1;
                        }
                        CACHED_BBOX_QUAD => {
                            let q0 = vaddq_f32(vld1q_f32(p.v.as_ptr()), offset_xy);
                            let q1 = vaddq_f32(vld1q_f32(p.v.as_ptr().add(4)), offset_xy);
                            let b = vaddq_f32(vld1q_f32(p.ob.as_ptr()), offset_xy);
                            let qb = vcombine_f32(
                                vget_low_f32(vrndmq_f32(b)),
                                vget_high_f32(vrndpq_f32(b)),
                            );
                            let vuv = vsetq_lane_f32::<1>(f32::from(p.flags), v_uv4);
                            let dst = spare.as_mut_ptr().add(out_n).cast::<f32>();
                            write_inst(dst, qb, q0, q1, vuv);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_inst(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    vuv,
                                );
                                first_written = Some(first_inst);
                            }
                            out_n += 1;
                        }
                        _ => {
                            let prev_n = out_n;
                            emit_cached_piece_general(
                                p,
                                &entry.extras,
                                &mut work,
                                base_inner,
                                rsf,
                                hw_dev,
                                cull_rect,
                                map_scaled,
                                map_local,
                                spare,
                                &mut out_n,
                            );
                            if want_first && prev_n == 0 && out_n > 0 {
                                first_written = Some(work);
                            }
                        }
                    }
                }
            }
            true
        } else {
            false
        };
        #[cfg(not(target_arch = "aarch64"))]
        let simd_done = false;
        if !simd_done {
            for p in &entry.pieces {
                match p.kind {
                    CACHED_ORIENTED_QUAD if p.has_extra == 0 => {
                        if shifted_cull.is_some_and(|cull| quad_culled(&p.v, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] + m4f, p.v[1] + m5f],
                            aspect: p.v[2] + m4f,
                            exponent: p.v[3] + m5f,
                            radii: [p.v[4] + m4f, p.v[5] + m5f, p.v[6] + m4f, p.v[7] + m5f],
                        };
                        work.bounds = p.ob;
                        work.uv[0] = 4.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    CACHED_BBOX_TRI => {
                        if shifted_cull.is_some_and(|cull| ob_culled(&p.ob, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] + m4f, p.v[1] + m5f],
                            aspect: p.v[2] + m4f,
                            exponent: p.v[3] + m5f,
                            radii: [p.v[4] + m4f, p.v[5] + m5f, 0.0, 0.0],
                        };
                        work.bounds = [
                            (p.ob[0] + m4f).floor(),
                            (p.ob[1] + m5f).floor(),
                            (p.ob[2] + m4f).ceil(),
                            (p.ob[3] + m5f).ceil(),
                        ];
                        work.uv[0] = 3.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    CACHED_BBOX_QUAD => {
                        if shifted_cull.is_some_and(|cull| ob_culled(&p.ob, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] + m4f, p.v[1] + m5f],
                            aspect: p.v[2] + m4f,
                            exponent: p.v[3] + m5f,
                            radii: [p.v[4] + m4f, p.v[5] + m5f, p.v[6] + m4f, p.v[7] + m5f],
                        };
                        work.bounds = [
                            (p.ob[0] + m4f).floor(),
                            (p.ob[1] + m5f).floor(),
                            (p.ob[2] + m4f).ceil(),
                            (p.ob[3] + m5f).ceil(),
                        ];
                        work.uv[0] = 4.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    _ => {
                        let prev_n = out_n;
                        emit_cached_piece_general(
                            p,
                            &entry.extras,
                            &mut work,
                            base_inner,
                            rsf,
                            hw_dev,
                            cull_rect,
                            map_scaled,
                            map_local,
                            spare,
                            &mut out_n,
                        );
                        if want_first && prev_n == 0 && out_n > 0 {
                            first_written = Some(work);
                        }
                    }
                }
            }
        }
    } else if scaled_axis_aligned {
        let rsf_lo = 1.5 * rsf - 1.5;
        let rsf_hi = -1.5 * rsf + 1.5;
        let bias_x_lo = 1.5 * rx - 1.5 + m4f;
        let bias_x_hi = -1.5 * rx + 1.5 + m4f;
        let offset_y_lo = 1.5 * ry - 1.5 + m5f;
        let offset_y_hi = -1.5 * ry + 1.5 + m5f;
        #[cfg(target_arch = "aarch64")]
        let simd_done = if scaled_cull.is_none() && positive_scale {
            use std::arch::aarch64::{
                float32x4_t, vcombine_f32, vdup_n_f32, vdupq_n_f32, vfmaq_f32, vget_high_f32,
                vget_low_f32, vld1q_f32, vrndmq_f32, vrndpq_f32, vsetq_lane_f32, vst1q_f32,
            };
            const {
                assert!(std::mem::size_of::<Instance>() == 176);
                assert!(std::mem::offset_of!(Instance, affine) == 0);
                assert!(std::mem::offset_of!(Instance, bounds) == 32);
                assert!(std::mem::offset_of!(Instance, shape) == 48);
                assert!(std::mem::offset_of!(Instance, inner) == 80);
                assert!(std::mem::offset_of!(Instance, color) == 112);
                assert!(std::mem::offset_of!(Instance, uv) == 128);
                assert!(std::mem::offset_of!(Instance, params) == 144);
                assert!(std::mem::offset_of!(Instance, meta) == 160);
            }
            let s_xy = [rx, ry, rx, ry];
            let o_xy = [m4f, m5f, m4f, m5f];
            let r_lh = [rsf_lo, rsf_lo, rsf_hi, rsf_hi];
            let b_lh = [bias_x_lo, offset_y_lo, bias_x_hi, offset_y_hi];
            // SAFETY: `aarch64` NEON is always available, every array has 4 `f32`s,
            // and `Instance` layout is verified at compile time above.
            unsafe {
                let tmpl_f32 = std::ptr::from_ref(&work).cast::<f32>();
                let v_aff0 = vld1q_f32(tmpl_f32);
                let v_aff1 = vld1q_f32(tmpl_f32.add(4));
                let v_inn0 = vld1q_f32(tmpl_f32.add(20));
                let v_inn1 = vld1q_f32(tmpl_f32.add(24));
                let v_col = vld1q_f32(tmpl_f32.add(28));
                let v_uv_base = vld1q_f32(tmpl_f32.add(32));
                let v_prm = vld1q_f32(tmpl_f32.add(36));
                let v_meta = vld1q_f32(tmpl_f32.add(40));
                let scale_xy = vld1q_f32(s_xy.as_ptr());
                let offset_xy = vld1q_f32(o_xy.as_ptr());
                let rsf_v = vdupq_n_f32(rsf);
                let vec_rsf_bias = vld1q_f32(r_lh.as_ptr());
                let ob_bias = vld1q_f32(b_lh.as_ptr());
                let zero2 = vdup_n_f32(0.0);
                let write_slot = |dst: *mut f32,
                                  qb: float32x4_t,
                                  q0: float32x4_t,
                                  q1: float32x4_t,
                                  uv0: f32,
                                  uv1: f32| {
                    let v_uv = vsetq_lane_f32::<1>(uv1, vsetq_lane_f32::<0>(uv0, v_uv_base));
                    vst1q_f32(dst, v_aff0);
                    vst1q_f32(dst.add(4), v_aff1);
                    vst1q_f32(dst.add(8), qb);
                    vst1q_f32(dst.add(12), q0);
                    vst1q_f32(dst.add(16), q1);
                    vst1q_f32(dst.add(20), v_inn0);
                    vst1q_f32(dst.add(24), v_inn1);
                    vst1q_f32(dst.add(28), v_col);
                    vst1q_f32(dst.add(32), v_uv);
                    vst1q_f32(dst.add(36), v_prm);
                    vst1q_f32(dst.add(40), v_meta);
                };
                for p in &entry.pieces {
                    match p.kind {
                        CACHED_ORIENTED_QUAD if p.has_extra == 0 => {
                            let q0 = vfmaq_f32(offset_xy, vld1q_f32(p.v.as_ptr()), scale_xy);
                            let q1 = vfmaq_f32(offset_xy, vld1q_f32(p.v.as_ptr().add(4)), scale_xy);
                            let qb = vfmaq_f32(vec_rsf_bias, vld1q_f32(p.ob.as_ptr()), rsf_v);
                            let uv1 = f32::from(p.flags);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_slot(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    4.0,
                                    uv1,
                                );
                                first_written = Some(first_inst);
                            }
                            write_slot(
                                spare[out_n].as_mut_ptr().cast::<f32>(),
                                qb,
                                q0,
                                q1,
                                4.0,
                                uv1,
                            );
                            out_n += 1;
                        }
                        CACHED_BBOX_TRI => {
                            let q0 = vfmaq_f32(offset_xy, vld1q_f32(p.v.as_ptr()), scale_xy);
                            let q1 = vcombine_f32(
                                vget_low_f32(vfmaq_f32(
                                    offset_xy,
                                    vld1q_f32(p.v.as_ptr().add(4)),
                                    scale_xy,
                                )),
                                zero2,
                            );
                            let b = vfmaq_f32(ob_bias, vld1q_f32(p.ob.as_ptr()), scale_xy);
                            let qb = vcombine_f32(
                                vget_low_f32(vrndmq_f32(b)),
                                vget_high_f32(vrndpq_f32(b)),
                            );
                            let uv1 = f32::from(p.flags);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_slot(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    3.0,
                                    uv1,
                                );
                                first_written = Some(first_inst);
                            }
                            write_slot(
                                spare[out_n].as_mut_ptr().cast::<f32>(),
                                qb,
                                q0,
                                q1,
                                3.0,
                                uv1,
                            );
                            out_n += 1;
                        }
                        CACHED_BBOX_QUAD => {
                            let q0 = vfmaq_f32(offset_xy, vld1q_f32(p.v.as_ptr()), scale_xy);
                            let q1 = vfmaq_f32(offset_xy, vld1q_f32(p.v.as_ptr().add(4)), scale_xy);
                            let b = vfmaq_f32(ob_bias, vld1q_f32(p.ob.as_ptr()), scale_xy);
                            let qb = vcombine_f32(
                                vget_low_f32(vrndmq_f32(b)),
                                vget_high_f32(vrndpq_f32(b)),
                            );
                            let uv1 = f32::from(p.flags);
                            if want_first && out_n == 0 {
                                let mut first_inst = work;
                                write_slot(
                                    std::ptr::from_mut(&mut first_inst).cast::<f32>(),
                                    qb,
                                    q0,
                                    q1,
                                    4.0,
                                    uv1,
                                );
                                first_written = Some(first_inst);
                            }
                            write_slot(
                                spare[out_n].as_mut_ptr().cast::<f32>(),
                                qb,
                                q0,
                                q1,
                                4.0,
                                uv1,
                            );
                            out_n += 1;
                        }
                        _ => {
                            let prev_n = out_n;
                            emit_cached_piece_general(
                                p,
                                &entry.extras,
                                &mut work,
                                base_inner,
                                rsf,
                                hw_dev,
                                cull_rect,
                                map_scaled,
                                map_local,
                                spare,
                                &mut out_n,
                            );
                            if want_first && prev_n == 0 && out_n > 0 {
                                first_written = Some(work);
                            }
                        }
                    }
                }
            }
            true
        } else {
            false
        };
        #[cfg(not(target_arch = "aarch64"))]
        let simd_done = false;
        if !simd_done {
            for p in &entry.pieces {
                match p.kind {
                    CACHED_ORIENTED_QUAD if p.has_extra == 0 => {
                        if scaled_cull.is_some_and(|cull| quad_culled(&p.v, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] * rx + m4f, p.v[1] * ry + m5f],
                            aspect: p.v[2] * rx + m4f,
                            exponent: p.v[3] * ry + m5f,
                            radii: [
                                p.v[4] * rx + m4f,
                                p.v[5] * ry + m5f,
                                p.v[6] * rx + m4f,
                                p.v[7] * ry + m5f,
                            ],
                        };
                        work.bounds = [
                            p.ob[0] * rsf + rsf_lo,
                            p.ob[1] * rsf + rsf_lo,
                            p.ob[2] * rsf + rsf_hi,
                            p.ob[3] * rsf + rsf_hi,
                        ];
                        work.uv[0] = 4.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    CACHED_BBOX_TRI if positive_scale => {
                        if scaled_cull.is_some_and(|cull| ob_culled(&p.ob, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] * rx + m4f, p.v[1] * ry + m5f],
                            aspect: p.v[2] * rx + m4f,
                            exponent: p.v[3] * ry + m5f,
                            radii: [p.v[4] * rx + m4f, p.v[5] * ry + m5f, 0.0, 0.0],
                        };
                        work.bounds = [
                            (p.ob[0] * rx + bias_x_lo).floor(),
                            (p.ob[1] * ry + offset_y_lo).floor(),
                            (p.ob[2] * rx + bias_x_hi).ceil(),
                            (p.ob[3] * ry + offset_y_hi).ceil(),
                        ];
                        work.uv[0] = 3.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    CACHED_BBOX_QUAD if positive_scale => {
                        if scaled_cull.is_some_and(|cull| ob_culled(&p.ob, cull)) {
                            continue;
                        }
                        work.shape = Shape {
                            half: [p.v[0] * rx + m4f, p.v[1] * ry + m5f],
                            aspect: p.v[2] * rx + m4f,
                            exponent: p.v[3] * ry + m5f,
                            radii: [
                                p.v[4] * rx + m4f,
                                p.v[5] * ry + m5f,
                                p.v[6] * rx + m4f,
                                p.v[7] * ry + m5f,
                            ],
                        };
                        work.bounds = [
                            (p.ob[0] * rx + bias_x_lo).floor(),
                            (p.ob[1] * ry + offset_y_lo).floor(),
                            (p.ob[2] * rx + bias_x_hi).ceil(),
                            (p.ob[3] * ry + offset_y_hi).ceil(),
                        ];
                        work.uv[0] = 4.0;
                        work.uv[1] = f32::from(p.flags);
                        if want_first && out_n == 0 {
                            first_written = Some(work);
                        }
                        spare[out_n].write(work);
                        out_n += 1;
                    }
                    _ => {
                        let prev_n = out_n;
                        emit_cached_piece_general(
                            p,
                            &entry.extras,
                            &mut work,
                            base_inner,
                            rsf,
                            hw_dev,
                            cull_rect,
                            map_scaled,
                            map_local,
                            spare,
                            &mut out_n,
                        );
                        if want_first && prev_n == 0 && out_n > 0 {
                            first_written = Some(work);
                        }
                    }
                }
            }
        }
    } else {
        for p in &entry.pieces {
            let prev_n = out_n;
            emit_cached_piece_general(
                p,
                &entry.extras,
                &mut work,
                base_inner,
                rsf,
                hw_dev,
                cull_rect,
                map_scaled,
                map_local,
                spare,
                &mut out_n,
            );
            if want_first && prev_n == 0 && out_n > 0 {
                first_written = Some(work);
            }
        }
    }
    debug_assert!(out_n <= reserve_count);
    // SAFETY: `spare[..out_n]` was initialized in-bounds after `reserve(reserve_count)`.
    unsafe {
        instances.set_len(first + out_n);
    }
    if want_first && let Some(ref first_inst) = first_written {
        instances.record_first_if_armed(first_inst);
    }
    Some(bounds)
}

#[inline]
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::suboptimal_flops,
    reason = "general cached piece projection covering joins, caps, and viewport culling"
)]
fn emit_cached_piece_general(
    p: &CachedPolylinePiece,
    extras: &[[f32; 4]],
    work: &mut Instance,
    base_inner: Shape,
    rsf: f32,
    hw_dev: f32,
    cull_rect: Option<[f32; 4]>,
    map_pt: impl Fn(f32, f32) -> [f32; 2],
    map_local: impl Fn(f32, f32) -> [f32; 2],
    spare: &mut [std::mem::MaybeUninit<Instance>],
    out_n: &mut usize,
) {
    match p.kind {
        CACHED_ORIENTED_QUAD => {
            let v0 = map_pt(p.v[0], p.v[1]);
            let v1 = map_pt(p.v[2], p.v[3]);
            let v2 = map_pt(p.v[4], p.v[5]);
            let v3 = map_pt(p.v[6], p.v[7]);
            if let Some([cx0, cy0, cx1, cy1]) = cull_rect {
                let x0 = v0[0].min(v1[0]).min(v2[0]).min(v3[0]);
                let y0 = v0[1].min(v1[1]).min(v2[1]).min(v3[1]);
                let x1 = v0[0].max(v1[0]).max(v2[0]).max(v3[0]);
                let y1 = v0[1].max(v1[1]).max(v2[1]).max(v3[1]);
                if x1 < cx0 || x0 > cx1 || y1 < cy0 || y0 > cy1 {
                    return;
                }
            }
            pack_quad32(work, [v0, v1, v2, v3]);
            work.bounds = [
                (p.ob[0] + 1.5) * rsf - 1.5,
                (p.ob[1] + 1.5) * rsf - 1.5,
                (p.ob[2] - 1.5) * rsf + 1.5,
                (p.ob[3] - 1.5) * rsf + 1.5,
            ];
            work.uv[0] = 4.0;
            work.uv[1] = f32::from(p.flags);
            if p.has_extra != 0 {
                let ex = extras[p.extra as usize];
                let cs = if (p.flags & 2048) != 0 {
                    map_local(ex[0], ex[1])
                } else {
                    [0.0, 0.0]
                };
                let ce = if (p.flags & 4096) != 0 {
                    map_local(ex[2], ex[3])
                } else {
                    [0.0, 0.0]
                };
                work.inner = Shape {
                    half: cs,
                    aspect: hw_dev,
                    exponent: 0.0,
                    radii: [ce[0], ce[1], 0.0, 0.0],
                };
                spare[*out_n].write(*work);
                *out_n += 1;
                work.inner = base_inner;
            } else {
                spare[*out_n].write(*work);
                *out_n += 1;
            }
        }
        CACHED_BBOX_QUAD => {
            let v0 = map_pt(p.v[0], p.v[1]);
            let v1 = map_pt(p.v[2], p.v[3]);
            let v2 = map_pt(p.v[4], p.v[5]);
            let v3 = map_pt(p.v[6], p.v[7]);
            let x0 = v0[0].min(v1[0]).min(v2[0]).min(v3[0]);
            let y0 = v0[1].min(v1[1]).min(v2[1]).min(v3[1]);
            let x1 = v0[0].max(v1[0]).max(v2[0]).max(v3[0]);
            let y1 = v0[1].max(v1[1]).max(v2[1]).max(v3[1]);
            if let Some([cx0, cy0, cx1, cy1]) = cull_rect
                && (x1 < cx0 || x0 > cx1 || y1 < cy0 || y0 > cy1)
            {
                return;
            }
            pack_quad32(work, [v0, v1, v2, v3]);
            work.bounds = [
                (x0 - 1.5).floor(),
                (y0 - 1.5).floor(),
                (x1 + 1.5).ceil(),
                (y1 + 1.5).ceil(),
            ];
            work.uv[0] = 4.0;
            work.uv[1] = f32::from(p.flags);
            spare[*out_n].write(*work);
            *out_n += 1;
        }
        CACHED_BBOX_TRI => {
            let v0 = map_pt(p.v[0], p.v[1]);
            let v1 = map_pt(p.v[2], p.v[3]);
            let v2 = map_pt(p.v[4], p.v[5]);
            let x0 = v0[0].min(v1[0]).min(v2[0]);
            let y0 = v0[1].min(v1[1]).min(v2[1]);
            let x1 = v0[0].max(v1[0]).max(v2[0]);
            let y1 = v0[1].max(v1[1]).max(v2[1]);
            if let Some([cx0, cy0, cx1, cy1]) = cull_rect
                && (x1 < cx0 || x0 > cx1 || y1 < cy0 || y0 > cy1)
            {
                return;
            }
            work.shape = Shape {
                half: v0,
                aspect: v1[0],
                exponent: v1[1],
                radii: [v2[0], v2[1], 0.0, 0.0],
            };
            work.bounds = [
                (x0 - 1.5).floor(),
                (y0 - 1.5).floor(),
                (x1 + 1.5).ceil(),
                (y1 + 1.5).ceil(),
            ];
            work.uv[0] = 3.0;
            work.uv[1] = f32::from(p.flags);
            spare[*out_n].write(*work);
            *out_n += 1;
        }
        CACHED_BBOX_PENT => {
            let v0 = map_pt(p.v[0], p.v[1]);
            let v1 = map_pt(p.v[2], p.v[3]);
            let v2 = map_pt(p.v[4], p.v[5]);
            let v3 = map_pt(p.v[6], p.v[7]);
            let ex = extras[p.extra as usize];
            let v4 = map_local(ex[0], ex[1]);
            let x0 = v0[0].min(v1[0]).min(v2[0]).min(v3[0]).min(v4[0]);
            let y0 = v0[1].min(v1[1]).min(v2[1]).min(v3[1]).min(v4[1]);
            let x1 = v0[0].max(v1[0]).max(v2[0]).max(v3[0]).max(v4[0]);
            let y1 = v0[1].max(v1[1]).max(v2[1]).max(v3[1]).max(v4[1]);
            if let Some([cx0, cy0, cx1, cy1]) = cull_rect
                && (x1 < cx0 || x0 > cx1 || y1 < cy0 || y0 > cy1)
            {
                return;
            }
            pack_quad32(work, [v0, v1, v2, v3]);
            work.inner.half = v4;
            work.bounds = [
                (x0 - 1.5).floor(),
                (y0 - 1.5).floor(),
                (x1 + 1.5).ceil(),
                (y1 + 1.5).ceil(),
            ];
            work.uv[0] = 5.0;
            work.uv[1] = f32::from(p.flags);
            spare[*out_n].write(*work);
            *out_n += 1;
            work.inner = base_inner;
        }
        CACHED_ROUND_CAP => {
            let c = map_pt(p.v[0], p.v[1]);
            let pad = hw_dev + 1.5;
            if let Some([cx0, cy0, cx1, cy1]) = cull_rect
                && (c[0] + pad < cx0 || c[0] - pad > cx1 || c[1] + pad < cy0 || c[1] - pad > cy1)
            {
                return;
            }
            let p0 = map_pt(p.v[2], p.v[3]);
            let p1 = map_pt(p.v[4], p.v[5]);
            work.shape = Shape {
                half: c,
                aspect: hw_dev,
                exponent: 0.0,
                radii: [p0[0], p0[1], p1[0], p1[1]],
            };
            work.bounds = [
                (c[0] - pad).floor(),
                (c[1] - pad).floor(),
                (c[0] + pad).ceil(),
                (c[1] + pad).ceil(),
            ];
            work.uv[0] = 1.0;
            work.uv[1] = 0.0;
            spare[*out_n].write(*work);
            *out_n += 1;
        }
        _ => {}
    }
}

/// Conservative upper bound on the number of standard deviations needed for a
/// shadow of opacity `alpha` to reach the same `0.00135` premultiplied tail
/// cutoff that `3.0σ` gives at full opacity (`0.5 * erfc(3 / sqrt(2)) ≈ 0.00135`).
///
/// Uses an IEEE-754 exponent/mantissa decomposition with the alternating-series
/// 5th-degree upper bound on `ln(1 + m)` so it stays strictly conservative
/// (`>= exact`) without calling `libm::log`.
#[inline]
#[expect(
    clippy::cast_possible_wrap,
    clippy::suboptimal_flops,
    reason = "f32 exponent fits i32; avoid libm fma on baseline x86-64"
)]
fn shadow_tail_sigmas(alpha: f32) -> f64 {
    // `-2 * ln(0.00135 * 2.5 * sqrt(2 * pi))`
    const NEG_TWO_LN_C: f64 = 9.544_831_803_358_79;
    let a = alpha.clamp(0.0, 1.0);
    if a >= 0.99 {
        return 3.0;
    }
    if a <= 0.0027 {
        return 0.0;
    }
    let bits = a.to_bits();
    let exp = ((bits >> 23) as i32) - 127;
    let m = f64::from(f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000) - 1.0);
    // Alternating Taylor series truncated at an odd positive term is a strict
    // upper bound on `ln(1 + m)` for all `m >= 0`.
    let ln1p_upper = m * (1.0 - m * (0.5 - m * (1.0 / 3.0 - m * (0.25 - 0.2 * m))));
    let ln_a_upper = f64::from(exp) * std::f64::consts::LN_2 + ln1p_upper;
    let k = (NEG_TWO_LN_C + 2.0 * ln_a_upper).max(0.0).sqrt();
    k.clamp(1.25, 3.0)
}

/// Peak channel magnitude of a premultiplied shadow color so HDR / wide-gamut
/// shadows keep full `3.0σ` support while SDR low-alpha shadows tighten cleanly.
#[inline]
const fn shadow_tail_intensity(color: [f32; 4]) -> f32 {
    color[0]
        .abs()
        .max(color[1].abs())
        .max(color[2].abs())
        .max(color[3].abs())
}

#[inline]
#[expect(
    clippy::suboptimal_flops,
    reason = "mul_add calls libm fma on baseline x86-64 without +fma"
)]
fn shadow_margin(sigma_eff: f64, color: [f32; 4], aa_margin: f64) -> f64 {
    let intensity = shadow_tail_intensity(color);
    let k = shadow_tail_sigmas(intensity);
    if sigma_eff >= 1.0 && intensity <= 1.0 {
        sigma_eff * k + 0.5
    } else {
        (sigma_eff * k).max(1.0) + aa_margin
    }
}

/// Tight device-space AABB of pixels where `inst` can produce non-zero
/// coverage, used to verify exact commutativity of shadow range hoisting.
#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::suboptimal_flops,
    reason = "f32 shadow sigma reach and avoiding libm fmaf on baseline x86-64"
)]
fn coverage_support_bbox(inst: &Instance, cached_alpha: &mut (u32, f32)) -> [f32; 4] {
    let kind = inst.meta[0];
    if kind == KIND_GLYPH || kind == KIND_SPAN {
        return inst.bounds;
    }
    if inst.affine[1] == 0.0 && inst.affine[2] == 0.0 {
        if kind == KIND_FILL {
            let cx = inst.affine[4];
            let cy = inst.affine[5];
            let rx = inst.affine[0].abs() * inst.shape.half[0] + 0.5;
            let ry = inst.affine[3].abs() * inst.shape.half[1] + 0.5;
            return [cx - rx, cy - ry, cx + rx, cy + ry];
        }
        if kind == KIND_SHADOW {
            let a = inst.affine[0];
            let d = inst.affine[3];
            let cx = inst.affine[4];
            let cy = inst.affine[5];
            let x0 = a * inst.bounds[0] + cx;
            let x1 = a * inst.bounds[2] + cx;
            let y0 = d * inst.bounds[1] + cy;
            let y1 = d * inst.bounds[3] + cy;
            if inst.params[0] == 0.0 {
                return [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
            }
            let intensity = shadow_tail_intensity(inst.color) * inst.params[1].abs();
            let bits = intensity.to_bits();
            let k = if bits == cached_alpha.0 {
                cached_alpha.1
            } else {
                let v = shadow_tail_sigmas(intensity) as f32;
                *cached_alpha = (bits, v);
                v
            };
            let rx = a.abs() * (inst.params[0] * k + inst.shape.half[0]);
            let ry = d.abs() * (inst.params[0] * k + inst.shape.half[1]);
            return [
                x0.min(x1).max(cx - rx),
                y0.min(y1).max(cy - ry),
                x0.max(x1).min(cx + rx),
                y0.max(y1).min(cy + ry),
            ];
        }
    }
    device_bbox(inst)
}

/// Computes the scale-invariant 1-quadrant shadow mask key and local flat-interior
/// half-extents `(fx_local, fy_local)` for a uniform circular rounded box.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "dimensionless shadow ratios are finite, non-negative, and bounded"
)]
fn shadow_mask_key_and_flat(shape: Shape, sigma: f32) -> Option<(glyph::ShadowMaskKey, [f32; 2])> {
    if sigma < 0.25 || !sigma.is_finite() || shape.aspect != 1.0 || shape.exponent != 2.0 {
        return None;
    }
    let hx = shape.half[0];
    let hy = shape.half[1];
    if !hx.is_finite() || !hy.is_finite() || hx < 0.0 || hy < 0.0 {
        return None;
    }
    let radius = shape.radii[0];
    if !radius.is_finite()
        || radius < 0.0
        || shape.radii[1] != radius
        || shape.radii[2] != radius
        || shape.radii[3] != radius
    {
        return None;
    }
    let r_clamped = radius.min(hx.min(hy));
    let inv_sigma = 1.0 / sigma;
    let r_norm = r_clamped * inv_sigma;
    if r_norm < glyph::SHADOW_MASK_MIN_R_OVER_SIGMA || r_norm > glyph::SHADOW_MASK_MAX_R_OVER_SIGMA
    {
        return None;
    }
    let support = glyph::SHADOW_MASK_SUPPORT_SIGMAS;
    let q_scale = glyph::SHADOW_MASK_KEY_SCALE;
    let inv_q = 1.0 / q_scale;
    let quant_axis = |half: f32| -> (u32, f32) {
        let half_norm = half * inv_sigma;
        let flat_norm = (half_norm - r_norm - support).max(0.0);
        let edge_norm = half_norm - flat_norm;
        let edge_q = edge_norm.mul_add(q_scale, 0.5) as u32;
        let flat_local = (edge_q as f32 * inv_q).mul_add(-sigma, half).max(0.0);
        (edge_q, flat_local)
    };
    let (ex, flat_x) = quant_axis(hx);
    let (ey, flat_y) = quant_axis(hy);
    let radius_q = (r_norm.mul_add(q_scale, 0.5) as u32).min(ex.min(ey));
    Some((
        glyph::ShadowMaskKey {
            ex,
            ey,
            radius: radius_q,
        },
        [flat_x, flat_y],
    ))
}

/// Greedily partitions a coverage-order pass's interleaved `Shadow` and
/// `Simple` ranges into waves where every `Shadow` range in a wave is pairwise
/// disjoint from every earlier `Simple` range in the same wave
/// (`∀ j < k in wave: support(S_k) ∩ support(P_j) = ∅`).
///
/// Returns an empty vector if wave hoisting would not strictly reduce the
/// number of partial-phase draws compared to `ranges.len()`.
#[expect(
    clippy::too_many_lines,
    reason = "greedy wave partition with fast union-box rejection"
)]
fn compute_hoisted_waves(
    ranges: &[DrawRange],
    instances: &[Instance],
    simple_bboxes: &mut Vec<[f32; 4]>,
) -> Vec<HoistedWave> {
    if ranges.len() < 4 || !ranges.iter().any(|r| r.variant == ShaderVariant::Shadow) {
        return Vec::new();
    }
    let mut expected_start = ranges[0].instances.start;
    let mut waves = Vec::new();
    let mut wave_range_start = 0_u32;
    let mut wave_inst_start = ranges[0].instances.start;
    let mut wave_shadow = 0_u32;
    let mut wave_simple = 0_u32;
    let mut simple_union = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    simple_bboxes.clear();
    let mut cached_alpha = (u32::MAX, 3.0_f32);
    for (ri, r) in ranges.iter().enumerate() {
        if r.gpu.is_some()
            || r.source.is_some()
            || r.image.is_some()
            || r.mask.is_some()
            || r.pipeline != PipelineKind::SrcOver
            || r.instances.start != expected_start
            || !matches!(r.variant, ShaderVariant::Simple | ShaderVariant::Shadow)
        {
            return Vec::new();
        }
        expected_start = r.instances.end;
        let slice = &instances[r.instances.start as usize..r.instances.end as usize];
        if slice.is_empty() {
            continue;
        }
        let mut bbox = [
            f32::INFINITY,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NEG_INFINITY,
        ];
        for inst in slice {
            let b = coverage_support_bbox(inst, &mut cached_alpha);
            if !b.iter().all(|v| v.is_finite()) {
                return Vec::new();
            }
            bbox[0] = bbox[0].min(b[0]);
            bbox[1] = bbox[1].min(b[1]);
            bbox[2] = bbox[2].max(b[2]);
            bbox[3] = bbox[3].max(b[3]);
        }
        let r_len = r.instances.end - r.instances.start;
        if r.variant == ShaderVariant::Shadow {
            let mut overlaps = false;
            if bbox[0] < simple_union[2]
                && bbox[2] > simple_union[0]
                && bbox[1] < simple_union[3]
                && bbox[3] > simple_union[1]
            {
                for sb in simple_bboxes.iter() {
                    if bbox[0] < sb[2] && bbox[2] > sb[0] && bbox[1] < sb[3] && bbox[3] > sb[1] {
                        overlaps = true;
                        break;
                    }
                }
            }
            if overlaps {
                let ri_u32 = u32::try_from(ri).expect("range index fits u32");
                waves.push(HoistedWave {
                    range_start: wave_range_start,
                    range_end: ri_u32,
                    inst_start: wave_inst_start,
                    shadow_count: wave_shadow,
                    simple_count: wave_simple,
                });
                wave_range_start = ri_u32;
                wave_inst_start = r.instances.start;
                wave_shadow = r_len;
                wave_simple = 0;
                simple_union = [
                    f32::INFINITY,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    f32::NEG_INFINITY,
                ];
                simple_bboxes.clear();
            } else {
                wave_shadow = wave_shadow.saturating_add(r_len);
            }
        } else {
            simple_union[0] = simple_union[0].min(bbox[0]);
            simple_union[1] = simple_union[1].min(bbox[1]);
            simple_union[2] = simple_union[2].max(bbox[2]);
            simple_union[3] = simple_union[3].max(bbox[3]);
            simple_bboxes.push(bbox);
            wave_simple = wave_simple.saturating_add(r_len);
        }
    }
    waves.push(HoistedWave {
        range_start: wave_range_start,
        range_end: u32::try_from(ranges.len()).expect("range count fits u32"),
        inst_start: wave_inst_start,
        shadow_count: wave_shadow,
        simple_count: wave_simple,
    });
    let hoisted_draws: usize = waves
        .iter()
        .map(|w| usize::from(w.shadow_count > 0) + usize::from(w.simple_count > 0))
        .sum();
    if hoisted_draws < ranges.len() {
        waves
    } else {
        Vec::new()
    }
}

/// Classifies the join between `prev` and `cur` from their tangents and lengths alone.
#[inline]
fn classify_polyline_join(
    prev: PolylineSeg,
    prev_is_open_start: bool,
    cur: PolylineSeg,
    cur_is_open_end: bool,
    dev_hw: f64,
    can_fuse_miter: bool,
    ml2: f64,
) -> PolylineJoin {
    // cos(90°): miter corners up to 90° whose outer edges extend along the
    // exact bisector `(miter, inner)` without needing a separate join instance.
    const FUSED_MITER_MIN_COS: f64 = 0.0;

    let t0 = prev.t;
    let t1 = cur.t;
    let cross = t0.cross(t1);
    let cos_a = t0.dot(t1);
    let foldback = 1.0 + cos_a <= 1e-4;
    if !foldback && cross.abs() <= 1e-5 {
        return PolylineJoin::Collinear;
    }
    let left_turn = cross >= 0.0;
    let inv = if foldback {
        f64::INFINITY
    } else {
        dev_hw / (1.0 + cos_a)
    };
    let d_in = if foldback {
        f64::INFINITY
    } else {
        inv * cross.abs()
    };
    if !foldback && d_in < 0.49 * prev.len.min(cur.len) {
        let sgn = if left_turn { -1.0 } else { 1.0 };
        let o0 = Vec2::new(-t0.y, t0.x) * sgn;
        let o1 = Vec2::new(-t1.y, t1.x) * sgn;
        let offset = (o0 + o1) * inv;
        let inner = cur.a - offset;
        if can_fuse_miter && cos_a >= FUSED_MITER_MIN_COS && 2.0 <= ml2 * (1.0 + cos_a) {
            return PolylineJoin::FusedMiter {
                left_turn,
                d_in,
                inner,
                miter: cur.a + offset,
            };
        }
        return PolylineJoin::Retract {
            left_turn,
            cos_a,
            d_in,
            inner,
        };
    }
    // Leave at least 51% of any segment with a join at its far end so a
    // retracted inner corner (`< 0.49 * seg_len`) never collapses
    // `verts[0]..verts[1]` to zero length.
    let max_prev = if prev_is_open_start {
        prev.len
    } else {
        0.49 * prev.len
    };
    let max_cur = if cur_is_open_end {
        cur.len
    } else {
        0.49 * cur.len
    };
    PolylineJoin::Bisect {
        left_turn,
        foldback,
        cos_a,
        u_cut: max_prev.min(max_cur).min(d_in),
    }
}

#[inline]
const fn unpack_device_vertex(inst: &Instance, idx: u32) -> [f32; 2] {
    match idx {
        0 => inst.shape.half,
        1 => [inst.shape.aspect, inst.shape.exponent],
        2 => [inst.shape.radii[0], inst.shape.radii[1]],
        3 => [inst.shape.radii[2], inst.shape.radii[3]],
        4 => inst.inner.half,
        5 => [inst.inner.aspect, inst.inner.exponent],
        6 => [inst.inner.radii[0], inst.inner.radii[1]],
        _ => [inst.inner.radii[2], inst.inner.radii[3]],
    }
}

#[cold]
#[inline(never)]
fn demote_simple_ranges(ranges: &mut [DrawRange]) {
    for range in ranges {
        if range.variant == ShaderVariant::Simple {
            range.variant = ShaderVariant::Full;
        }
    }
}

#[inline]
fn analytic_device_bbox(inst: &Instance) -> [f32; 4] {
    if inst.meta[0] == KIND_POLYLINE {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "uv[1] holds a 24-bit non-negative flags integer"
        )]
        let flags = inst.uv[1] as u32;
        if (flags & 2048) != 0 {
            let n = flags & 15;
            let k = (flags >> 12) & 7;
            let a = unpack_device_vertex(inst, k);
            let b = unpack_device_vertex(inst, if k + 1 == n { 0 } else { k + 1 });
            // Conservative device-space AABB around segment `a..b` using the
            // quad's maximum axial/transverse margin (including miter tip reach).
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let seg_len = dx.hypot(dy);
            let pad = inst.bounds[3]
                .max(-inst.bounds[0])
                .max(inst.bounds[2] - seg_len);
            return [
                a[0].min(b[0]) - pad,
                a[1].min(b[1]) - pad,
                a[0].max(b[0]) + pad,
                a[1].max(b[1]) + pad,
            ];
        }
        return inst.bounds;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "uv[1] holds a 13-bit non-negative flags integer"
    )]
    let flags = inst.uv[1] as u32;
    if (flags & 512) != 0 {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for k in 0..4 {
            let v = unpack_device_vertex(inst, k);
            min_x = min_x.min(v[0]);
            min_y = min_y.min(v[1]);
            max_x = max_x.max(v[0]);
            max_y = max_y.max(v[1]);
        }
        if (flags & (2048 | 4096)) != 0 {
            let r = unpack_device_vertex(inst, 5)[0];
            if (flags & 2048) != 0 {
                let c = unpack_device_vertex(inst, 4);
                min_x = min_x.min(c[0] - r);
                min_y = min_y.min(c[1] - r);
                max_x = max_x.max(c[0] + r);
                max_y = max_y.max(c[1] + r);
            }
            if (flags & 4096) != 0 {
                let c = unpack_device_vertex(inst, 6);
                min_x = min_x.min(c[0] - r);
                min_y = min_y.min(c[1] - r);
                max_x = max_x.max(c[0] + r);
                max_y = max_y.max(c[1] + r);
            }
        }
        return [min_x - 1.5, min_y - 1.5, max_x + 1.5, max_y + 1.5];
    }
    inst.bounds
}

/// An instance's device-space bounds: `bounds` transformed by `affine`,
/// unless the kind is already device space (`KIND_GLYPH`, `KIND_SPAN`,
/// `KIND_REGION`, `KIND_CONVEX`, `KIND_POLYLINE`).
#[expect(
    clippy::many_single_char_names,
    reason = "a..f are the conventional affine coefficient names"
)]
#[inline]
#[expect(
    clippy::suboptimal_flops,
    reason = "mul_add calls libm fmaf on baseline x86-64 without +fma"
)]
pub(super) fn device_bbox(inst: &Instance) -> [f32; 4] {
    let kind = inst.meta[0];
    if kind >= KIND_GLYPH {
        if kind <= KIND_REGION {
            return inst.bounds;
        }
        if kind >= KIND_CONVEX {
            return analytic_device_bbox(inst);
        }
    }
    let [a, b, c, d, e, f, _, _] = inst.affine;
    if b == 0.0 && c == 0.0 {
        let x0 = a * inst.bounds[0] + e;
        let x1 = a * inst.bounds[2] + e;
        let y0 = d * inst.bounds[1] + f;
        let y1 = d * inst.bounds[3] + f;
        return [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    }
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for (x, y) in [
        (inst.bounds[0], inst.bounds[1]),
        (inst.bounds[2], inst.bounds[1]),
        (inst.bounds[0], inst.bounds[3]),
        (inst.bounds[2], inst.bounds[3]),
    ] {
        let dx = a * x + c * y + e;
        let dy = b * x + d * y + f;
        min[0] = min[0].min(dx);
        min[1] = min[1].min(dy);
        max[0] = max[0].max(dx);
        max[1] = max[1].max(dy);
    }
    [min[0], min[1], max[0], max[1]]
}

/// Whether two `[x0, y0, x1, y1]` boxes overlap in area.
fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

/// Whether every instance's device bbox is pairwise non-overlapping —
/// O(n²) up to 256 instances, a sort-by-x sweep beyond.
fn bboxes_disjoint(instances: &[Instance]) -> bool {
    if instances.len() <= 256 {
        let mut boxes = Vec::with_capacity(instances.len());
        for inst in instances {
            let a = device_bbox(inst);
            if boxes.iter().any(|b| boxes_overlap(*b, a)) {
                return false;
            }
            boxes.push(a);
        }
        return true;
    }
    let mut boxes = Vec::with_capacity(instances.len());
    for inst in instances {
        let b = device_bbox(inst);
        // Splitting a draw into border strips can put intersecting boxes a
        // few instances apart. Check a bounded prefix pairwise before sorting;
        // after that, checking neighbors keeps the extra work linear.
        let recent = if boxes.len() < 32 {
            boxes.as_slice()
        } else {
            &boxes[boxes.len() - 1..]
        };
        if recent.iter().any(|a| boxes_overlap(*a, b)) {
            return false;
        }
        boxes.push(b);
    }
    boxes.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut reach = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for b in boxes {
        if b[0] >= reach {
            reach = b[2];
            y0 = b[1];
            y1 = b[3];
        } else {
            // x overlaps the running interval: check its y span.
            if b[1] < y1 && b[3] > y0 {
                return false;
            }
            reach = reach.max(b[2]);
            y0 = y0.min(b[1]);
            y1 = y1.max(b[3]);
        }
    }
    true
}

/// The union device bbox of `instances` clipped to the surface, inflated
/// by one pixel and integer-rounded, as `(x, y, w, h)`; `[0, 0, 0, 0]`
/// when empty.
fn tight_region(instances: &[Instance], width: u32, height: u32) -> [u32; 4] {
    union_region(instances.iter().map(device_bbox), width, height)
}

/// The union device bbox of `bboxes` (non-finite boxes skipped), inflated
/// by one pixel, integer-rounded and clipped to `width`×`height`, as
/// `(x, y, w, h)`; `[0, 0, 0, 0]` when empty.
pub(super) fn union_region(
    bboxes: impl IntoIterator<Item = [f32; 4]>,
    width: u32,
    height: u32,
) -> [u32; 4] {
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for b in bboxes {
        if b.iter().any(|v| !v.is_finite()) {
            continue;
        }
        min[0] = min[0].min(b[0]);
        min[1] = min[1].min(b[1]);
        max[0] = max[0].max(b[2]);
        max[1] = max[1].max(b[3]);
    }
    padded_region(min, max, width, height)
}

/// Capture the body's support plus the convolution reach, retaining the
/// padded viewport's offscreen contributors.
fn shadow_region(frame: &Frame, last: usize, padding: [u32; 2]) -> [u32; 4] {
    let support = shadow_support(frame, last);
    if support[2] == 0 || support[3] == 0 {
        return [0; 4];
    }
    let [_, _, width, height] = frame.passes[last].region;
    let x = support[0].saturating_sub(padding[0]);
    let y = support[1].saturating_sub(padding[1]);
    let end_x = (support[0] + support[2])
        .saturating_add(padding[0])
        .min(width);
    let end_y = (support[1] + support[3])
        .saturating_add(padding[1])
        .min(height);
    [x, y, end_x - x, end_y - y]
}

/// The texel region of a shadow capture that can hold nonzero input to
/// its convolution: the union of everything drawn into its scratch depth
/// since the depth's last clear — the silhouette scope opens it with a
/// transparent one — translated to the capture's texel origin, padded and
/// clipped to the extents of the pass at `last`. Draws into nested scratch
/// depths are not members of the union; their composites into this depth are, since every pixel
/// a pass writes comes through a drawn instance. A GPU-routed path's
/// range contributes its anchor instance's conservative bound, and a
/// coverage-tier polygon is bounded by the source instance it copies.
/// A filtered pass can grow content past its draws' bounds, so its
/// explicit region joins the union; `capture` and `backdrop_copy` never
/// write the depth (the former is backdrop-only, the latter reads it).
#[expect(
    clippy::cast_precision_loss,
    reason = "pass region coordinates are small positive integers"
)]
pub fn shadow_support(frame: &Frame, last: usize) -> [u32; 4] {
    let target = frame.passes[last].target;
    let [x, y, width, height] = frame.passes[last].region;
    let first = frame.passes[..=last]
        .iter()
        .rposition(|pass| pass.target == target && pass.clear.is_some())
        .expect("a shadow capture opens its depth with a clear");
    union_region(
        frame.passes[first..=last]
            .iter()
            .enumerate()
            .filter(|(_, pass)| pass.target == target)
            .flat_map(|(index, pass)| {
                let filtered = frame
                    .filters
                    .iter()
                    .any(|&(pass_index, _)| pass_index == first + index)
                    .then(|| {
                        let [rx, ry, rw, rh] = pass.region;
                        let (ow, oh) = frame.filter_output_size(first + index).unwrap_or((rw, rh));
                        [rx, ry, rw.max(ow), rh.max(oh)]
                    });
                pass.ranges
                    .iter()
                    .flat_map(|range| {
                        frame.instances
                            [range.instances.start as usize..range.instances.end as usize]
                            .iter()
                    })
                    .map(device_bbox)
                    .chain(filtered.map(|[x, y, w, h]| {
                        [
                            x as f32,
                            y as f32,
                            x.saturating_add(w) as f32,
                            y.saturating_add(h) as f32,
                        ]
                    }))
                    .map(move |[x0, y0, x1, y1]| {
                        [x0 - x as f32, y0 - y as f32, x1 - x as f32, y1 - y as f32]
                    })
            }),
        width,
        height,
    )
}

/// The `[x, y, w, h]` texel region covering the device rect `bounds`
/// (`x0, y0, x1, y1`): floor / ceil, clamped to the surface.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "region coordinates are finite, non-negative and below the surface size"
)]
fn covering_region(bounds: [f32; 4], width: f32, height: f32) -> [u32; 4] {
    let x0 = bounds[0].floor().max(0.0);
    let y0 = bounds[1].floor().max(0.0);
    let x1 = bounds[2].ceil().min(width);
    let y1 = bounds[3].ceil().min(height);
    [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
}

/// The `[x, y, w, h]` texel region covering a float bbox: floor−1 / ceil+1,
/// clamped to the surface, `[0, 0, 0, 0]` when empty.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "region coordinates are finite, non-negative and below the surface size"
)]
fn padded_region(min: [f32; 2], max: [f32; 2], width: u32, height: u32) -> [u32; 4] {
    let x0 = (min[0].floor() - 1.0).max(0.0);
    let y0 = (min[1].floor() - 1.0).max(0.0);
    let x1 = (max[0].ceil() + 1.0).min(width as f32);
    let y1 = (max[1].ceil() + 1.0).min(height as f32);
    if x1 <= x0 || y1 <= y0 {
        return [0, 0, 0, 0];
    }
    [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
}

/// The device region a destructive composite covers: the clip's extent,
/// or the whole parent when there is no clip. Without an axis-aligned
/// rect, the conservative bbox is the clip shape's half extents mapped to
/// device space (`inv` maps device to clip-local, so `inv⁻¹` maps back);
/// the clip shape itself still bounds coverage per pixel.
#[expect(
    clippy::cast_possible_truncation,
    reason = "clip extents fit the f32 surface space"
)]
fn clip_region(clip: Option<DeviceClip>, width: u32, height: u32) -> [u32; 4] {
    let Some(clip) = clip else {
        return [0, 0, width, height];
    };
    if let Some(rect) = clip.aligned_rect {
        return padded_region(
            [rect.x0 as f32, rect.y0 as f32],
            [rect.x1 as f32, rect.y1 as f32],
            width,
            height,
        );
    }
    let inv = clip.inv.inverse();
    let (hx, hy) = clip.shape.half.into();
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for (x, y) in [(hx, hy), (-hx, hy), (hx, -hy), (-hx, -hy)] {
        let p = inv * Point::new(f64::from(x), f64::from(y));
        min[0] = min[0].min(p.x as f32);
        min[1] = min[1].min(p.y as f32);
        max[0] = max[0].max(p.x as f32);
        max[1] = max[1].max(p.y as f32);
    }
    padded_region(min, max, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cherenkov::testing::LayerOp;

    /// Clips `layer` to `shape` at once.
    const fn clip(layer: LayerId, shape: ShapeData) -> LayerOp {
        LayerOp::Clip(
            layer,
            Some(cherenkov::Retarget {
                target: shape,
                animation: None,
                start: None,
            }),
        )
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "a coverage-order pass emits at most MAX_PASS_INSTANCES")
    )]
    fn an_instance_past_the_pass_bound_still_gets_an_index() {
        let index = |count: usize| u32::try_from(count).unwrap();
        assert_eq!(
            instance_index(MAX_PASS_INSTANCES),
            index(MAX_PASS_INSTANCES)
        );
        let past = MAX_PASS_INSTANCES + 1;
        assert_eq!(instance_index(past), index(past));
    }

    #[test]
    fn command_damage_survives_content_replacement_and_resource_invalidation() {
        use cherenkov::{Draw as _, Picture};

        let (device, _queue) = device_and_queue().expect("GPU device for lowering test");
        let atlas = Atlas::new(&device, u64::MAX);
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &FxHashMap::default(),
            images: &FxHashMap::default(),
            bitmaps: &FxHashMap::default(),
            content: &FxHashMap::default(),
        };
        let tree = SurfaceTree::new();
        let root = tree.root();
        let picture = |x: f64| {
            Picture::record(|r| {
                r.fill(Rect::new(x, 10.0, x + 8.0, 18.0), WorkingColor::WHITE);
            })
        };
        let mut caches = FxHashMap::from_iter([(root, ContentData::new(picture(10.0)))]);
        let mut frame = Frame::default();
        let mut anchors = AnchorScratch::default();
        let mut rasters = path::EmitScratch::new();
        let mut history = super::super::damage::Commands::default();
        let mut draw = |caches: &mut FxHashMap<LayerId, ContentData>| {
            frame.reset();
            let mut lowering = Lowering::new(
                &mut frame,
                (256, 256),
                &mut anchors,
                &mut rasters,
                Some(test_limit()),
            );
            lowering
                .prepare(caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
                .expect("prepare content");
            lowering
                .run(
                    &tree,
                    caches,
                    (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                    &glyphs,
                    &FxHashMap::default(),
                    FxHashMap::default(),
                    &super::super::planes::Plan::default(),
                )
                .expect("lower scene");
            history.update(&frame);
            let area = history.pixels();
            history.submitted();
            area
        };
        assert_eq!(draw(&mut caches), 256 * 256);
        assert_eq!(draw(&mut caches), 0, "retained command stays clean");
        caches
            .get_mut(&root)
            .expect("root content")
            .replace(picture(10.0));
        assert!(!caches[&root].retained.realizations().is_empty());
        assert_eq!(draw(&mut caches), 0, "equivalent replacement stays clean");
        caches
            .get_mut(&root)
            .expect("root content")
            .replace(picture(70.0));
        assert!(caches[&root].retained.realizations().is_empty());
        let moved = draw(&mut caches);
        assert!(
            moved > 0 && moved < 256 * 256 / 20,
            "small movement remains below five percent"
        );
        caches.get_mut(&root).expect("root content").invalidate();
        assert!(caches[&root].retained.realizations().is_empty());
        let invalidated = draw(&mut caches);
        assert!(
            invalidated > 0 && invalidated < moved,
            "only the current position is invalidated"
        );
        caches
            .get_mut(&root)
            .expect("root content")
            .replace(Picture::record(|_| {}));
        assert_eq!(
            draw(&mut caches),
            invalidated,
            "removal keeps the old footprint after cache retirement"
        );
        assert_eq!(
            draw(&mut caches),
            0,
            "submitted removal retires its footprint"
        );
    }

    /// The default device's coverage binding limit, which every engine
    /// device requests (`render/mod.rs`).
    fn test_limit() -> CoverageLimit {
        CoverageLimit::new(&wgpu::Limits::default())
    }

    /// A retained leaf's stored route decisions agree with the predicate
    /// at every placement whose grid size they cover, and they cover
    /// every size a fractional translation of an unclipped grid takes.
    #[test]
    fn route_window_matches_the_predicate() {
        let mut geometry = BezPath::new();
        for index in 0..1024 {
            let x = f64::from(index % 32) * 3.0;
            let y = f64::from(index / 32) * 3.0;
            // Unit squares on a 32x32 stride-3 grid span 94x94 (inflated
            // 96x96), so fractional translations cross a 16x4 tile boundary.
            geometry.move_to((x, y));
            geometry.line_to((x + 1.0, y));
            geometry.line_to((x + 1.0, y + 1.0));
            geometry.line_to((x, y + 1.0));
            geometry.close_path();
        }
        let surface = (128.0, 128.0);
        let origin = Vec2::new(16.0, 16.0);
        let path = path::prepare_gpu(geometry.elements(), Affine::translate(origin), surface);
        assert!(
            !path.bound.clipped,
            "the window anchors on an unclipped grid"
        );
        let mut frame = Frame::default();
        let mut anchors = AnchorScratch::default();
        let mut raster = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (128, 128),
            &mut anchors,
            &mut raster,
            Some(test_limit()),
        );
        // The smallest binding limit that admits the anchor grid refuses
        // the larger grids around it, so the window holds both decisions.
        let limit = |bytes| {
            CoverageLimit::new(&wgpu::Limits {
                max_storage_buffer_binding_size: bytes,
                max_buffer_size: bytes,
                ..wgpu::Limits::default()
            })
        };
        let (mut refused, mut fits) = (0, wgpu::Limits::default().max_buffer_size);
        assert!(lowering.automatic_gpu(&path, &path.bound));
        while fits - refused > 1 {
            let bytes = refused + (fits - refused) / 2;
            lowering.compute = Some(limit(bytes));
            if lowering.automatic_gpu(&path, &path.bound) {
                fits = bytes;
            } else {
                refused = bytes;
            }
        }
        lowering.compute = Some(limit(fits));
        let window = lowering.route_window(&path, [path.bound.grid_w, path.bound.grid_h]);
        let (mut admitted, mut covered) = (0, 0);
        for step in -160..=160 {
            let translation = origin + Vec2::new(f64::from(step) * 0.37, f64::from(step) * 0.21);
            let bound = path.bound_at(translation, surface);
            let decision = window.decision([bound.grid_w, bound.grid_h]);
            if let Some(gpu) = decision {
                assert_eq!(
                    gpu,
                    lowering.automatic_gpu(&path, &bound),
                    "{translation:?}"
                );
                covered += 1;
                admitted += usize::from(gpu);
            }
            if !bound.clipped {
                assert!(decision.is_some(), "an unclipped placement {translation:?}");
            }
        }
        assert!(
            admitted > 0 && covered > admitted,
            "{admitted} of {covered}"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "three coverage-route cases, the GPU one over three frames"
    )]
    fn automatic_coverage_retains_gpu_emissions() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Kind {
            Fill,
            ShaderFill,
            Stroke,
            Dashed,
            ShaderStroke,
            RoundedStroke,
        }

        let make_shader_paint = || {
            ResolvedPaint::Shader(Box::new(super::super::prepared::ResolvedShader {
                source: cherenkov::ShaderPaint {
                    shader: cherenkov::ShaderId::new(1),
                    uniforms: Vec::new(),
                },
                sampling: Affine::IDENTITY,
            }))
        };

        let (device, _queue) = device_and_queue().expect("coverage test device");
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let content = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &content,
        };
        // Fills and strokes of a large path take the GPU route when the
        // device computes; a stroke ships its centerline as records, and a
        // shader-painted stroke keeps its kurbo outline on the fill route.
        // Only shader-painted paths retain `local_bounds`.
        // `frames` is 3 where the leaf retains: a hit, then a translation.
        for (has_compute, kind, large, gpu) in [
            (true, Kind::Fill, false, false),
            (true, Kind::Fill, true, true),
            (true, Kind::ShaderFill, true, true),
            (false, Kind::Fill, true, false),
            (true, Kind::Stroke, true, true),
            (true, Kind::Stroke, false, false),
            (false, Kind::Stroke, true, false),
            (true, Kind::Dashed, true, true),
            (true, Kind::Dashed, false, false),
            (false, Kind::Dashed, true, false),
            (true, Kind::ShaderStroke, true, true),
            (true, Kind::RoundedStroke, true, true),
        ] {
            let shader_paint = matches!(kind, Kind::ShaderFill | Kind::ShaderStroke);
            let op = match kind {
                Kind::Fill | Kind::ShaderFill => {
                    let rectangles = if large { 1024 } else { 1 };
                    let mut geometry = BezPath::new();
                    for index in 0..rectangles {
                        let x = f64::from(index % 32) * 3.0;
                        let y = f64::from(index / 32) * 3.0;
                        geometry.move_to((x, y));
                        geometry.line_to((x + 2.0, y));
                        geometry.line_to((x + 2.0, y + 2.0));
                        geometry.line_to((x, y + 2.0));
                        geometry.close_path();
                    }
                    let elements = geometry.into_iter().collect::<Vec<_>>();
                    Op::Path {
                        local: Affine::IDENTITY,
                        rule: FillRule::NonZero,
                        complexity: path::Complexity::of(&elements),
                        outline: super::super::prepared::Outline::Fill {
                            content: path::hash_elements(&elements, FillRule::NonZero as u64),
                            elements: elements.into(),
                        },
                        paint: if shader_paint {
                            make_shader_paint()
                        } else {
                            ResolvedPaint::Solid([1.0; 4])
                        },
                    }
                }
                Kind::Stroke | Kind::Dashed | Kind::ShaderStroke | Kind::RoundedStroke => {
                    let lines = if kind == Kind::RoundedStroke {
                        400
                    } else if large {
                        2100
                    } else {
                        8
                    };
                    let mut geometry = BezPath::new();
                    for index in 0..lines {
                        let x = f64::from(index % 40) * 3.0;
                        let y = f64::from(index % 2).mul_add(1.5, f64::from(index / 40) * 2.0);
                        // Start a new subpath every 4 vertices so both small
                        // and large cases exercise the general stroke route
                        // rather than the single-subpath analytic polyline path.
                        if index % 4 == 0 {
                            geometry.move_to((x, y));
                        } else {
                            geometry.line_to((x, y));
                        }
                    }
                    if kind == Kind::RoundedStroke {
                        geometry.apply_affine(Affine::translate((8.0, 8.0)) * Affine::scale(0.5));
                    }
                    let shape = ShapeData::Path {
                        elements: geometry.into_iter().collect(),
                        rule: FillRule::NonZero,
                    };
                    let mut stroke = if kind == Kind::RoundedStroke {
                        kurbo::Stroke::new(8.0)
                            .with_join(kurbo::Join::Round)
                            .with_caps(kurbo::Cap::Round)
                    } else {
                        kurbo::Stroke::new(1.0)
                    };
                    if kind == Kind::Dashed {
                        stroke = stroke.with_dashes(0.5, [3.0, 2.0]);
                    }
                    Op::Path {
                        local: Affine::IDENTITY,
                        rule: FillRule::NonZero,
                        complexity: path::Complexity::of_shape(&shape),
                        outline: super::super::prepared::Outline::Stroke { shape, stroke },
                        paint: if shader_paint {
                            make_shader_paint()
                        } else {
                            ResolvedPaint::Solid([1.0; 4])
                        },
                    }
                }
            };
            // A shader paint reads device bounds, so a translation does not
            // re-place it: it is checked for its route on one frame.
            let frames = if gpu && !shader_paint { 3 } else { 1 };
            let mut cache = Realization::default();
            let mut retained = ContentData::new(cherenkov::Picture::record(|_| {}));
            let mut previous_geometry = None;
            let mut previous_draw = std::ptr::null();
            {
                // Offscreen paths prepare neither CPU nor GPU geometry, and
                // become visible normally when moved back into the target.
                let mut frame = Frame::default();
                let mut anchors = AnchorScratch::default();
                let mut raster = path::EmitScratch::new();
                let mut lowering = Lowering::new(
                    &mut frame,
                    (128, 128),
                    &mut anchors,
                    &mut raster,
                    has_compute.then(test_limit),
                );
                lowering.begin_pass(Target::Part(0), None);
                lowering.transform = Affine::translate((1000.25, 1000.25));
                lowering
                    .leaf(
                        (0, &op),
                        None,
                        &mut cache,
                        &mut retained.storage,
                        &glyphs,
                        &cherenkov::DisplayList::default(),
                    )
                    .expect("offscreen automatic coverage");
                assert_eq!(lowering.paths_rasterized(), 0);
                assert!(lowering.pending.is_empty());
                assert!(lowering.frame.instances.is_empty());
                assert!(
                    cache
                        .data
                        .as_ref()
                        .expect("empty emission retained")
                        .geometry
                        .is_none()
                );
                assert!(retained.storage.geometry.entries.is_empty());
                assert!(retained.storage.gpu_paths.is_empty());
            }

            let templates_before = retained.storage.templates.len();
            // CPU pending atlas patches are applied by the renderer before reuse.
            // The GPU leaf's second frame hits the retained emission and
            // re-pushes its draw record — the coverage entry joins at
            // commit, not here — and its third, translated, re-places
            // the emission in place (#3081).
            for iteration in 0..frames {
                retained.storage.retain_gpu_paths(std::slice::from_ref(&op));
                let mut frame = Frame::default();
                let mut anchors = AnchorScratch::default();
                let mut raster = path::EmitScratch::new();
                let mut lowering = Lowering::new(
                    &mut frame,
                    (128, 128),
                    &mut anchors,
                    &mut raster,
                    has_compute.then(test_limit),
                );
                lowering.begin_pass(Target::Part(0), None);
                let moved = iteration == 2;
                if moved {
                    lowering.transform = Affine::translate((5.25, 3.0));
                }
                let changed = lowering
                    .leaf(
                        (0, &op),
                        None,
                        &mut cache,
                        &mut retained.storage,
                        &glyphs,
                        &cherenkov::DisplayList::default(),
                    )
                    .expect("automatic coverage");
                assert_eq!(changed, iteration != 1, "only the unmoved frame hits");
                let tasks = lowering
                    .pending
                    .iter()
                    .filter(|task| matches!(task, PendingRaster::GpuPath { .. }))
                    .count();
                assert_eq!(
                    tasks,
                    usize::from(gpu),
                    "compute={has_compute}, kind={kind:?}, large={large}"
                );
                assert_eq!(lowering.paths_rasterized(), u32::from(!gpu));
                assert!(cache.valid, "every leaf's emission retains");
                let emission = cache.data.as_ref().expect("the leaf retains an emission");
                assert_eq!(emission.gpu.is_some(), gpu);
                if gpu {
                    assert_eq!(
                        emission.instances.len(),
                        1,
                        "the draw's anchor retains like any instance"
                    );
                    let prepared = &retained.storage.gpu_paths[&0];
                    let draw_path = &emission.gpu.as_ref().expect("gpu draw").path;
                    assert!(
                        Arc::ptr_eq(&draw_path.elements, &prepared.path.elements)
                            && Arc::ptr_eq(&draw_path.strokes, &prepared.path.strokes),
                        "the retained draw shares the prepared geometry"
                    );
                    // A compute stroke ships records and no outline; a
                    // fill, or a shader-painted stroke, ships elements.
                    let compute_stroke =
                        matches!(kind, Kind::Stroke | Kind::Dashed | Kind::RoundedStroke);
                    assert_eq!(prepared.path.strokes.is_empty(), !compute_stroke);
                    assert_eq!(prepared.path.elements.is_empty(), compute_stroke);
                    assert_eq!(prepared.path.dash.is_some(), kind == Kind::Dashed);
                    assert_eq!(prepared.local_bounds.is_some(), shader_paint);
                    let geometry = if compute_stroke {
                        Arc::as_ptr(&prepared.path.strokes).cast::<u8>()
                    } else {
                        Arc::as_ptr(&prepared.path.elements).cast::<u8>()
                    };
                    if iteration > 0 {
                        assert_eq!(
                            previous_geometry.expect("prepared geometry"),
                            geometry,
                            "a leaf hit rebuilds no prepared geometry"
                        );
                    }
                    previous_geometry = Some(geometry);
                    let draw = emission.gpu.as_ref().expect("gpu draw");
                    if moved {
                        assert!(
                            std::ptr::eq(Arc::as_ptr(draw), previous_draw),
                            "a translated leaf rewrites its draw record in place"
                        );
                        assert_eq!(draw.shift, [5, 3]);
                        assert_eq!(emission.transform, Affine::translate((5.25, 3.0)));
                        assert_eq!(
                            (
                                retained.storage.instances.len(),
                                retained.storage.templates.len()
                            ),
                            (1, templates_before + 1),
                            "re-placement does not grow the retained storage"
                        );
                    }
                    previous_draw = Arc::as_ptr(draw);
                }
            }
            if gpu && matches!(kind, Kind::Fill | Kind::Stroke) {
                let mut shader_op = op;
                if let Op::Path { paint, .. } = &mut shader_op {
                    *paint = make_shader_paint();
                }
                cache.valid = false;
                retained
                    .storage
                    .retain_gpu_paths(std::slice::from_ref(&shader_op));
                let mut frame = Frame::default();
                let mut anchors = AnchorScratch::default();
                let mut raster = path::EmitScratch::new();
                let mut lowering = Lowering::new(
                    &mut frame,
                    (128, 128),
                    &mut anchors,
                    &mut raster,
                    has_compute.then(test_limit),
                );
                lowering.begin_pass(Target::Part(0), None);
                lowering
                    .leaf(
                        (0, &shader_op),
                        None,
                        &mut cache,
                        &mut retained.storage,
                        &glyphs,
                        &cherenkov::DisplayList::default(),
                    )
                    .expect("shader paint after non-shader cache entry");
                let prepared = &retained.storage.gpu_paths[&0];
                assert!(prepared.local_bounds.is_some());
                assert!(prepared.path.strokes.is_empty());
                assert!(!prepared.path.elements.is_empty());
            }
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "constructs synthetic GPU paths and verifies cumulative cap fallback end-to-end"
    )]
    fn automatic_route_caps_cumulative_gpu_arena_bytes() {
        let (device, _queue) = device_and_queue().expect("coverage test device");
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let content = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &content,
        };
        let make_op = |variant: u32| {
            let mut geometry = BezPath::new();
            for index in 0..1024 {
                let jitter = if index == 1 {
                    f64::from(variant) * 0.001
                } else {
                    0.0
                };
                let x = f64::mul_add(f64::from(index % 32), 3.0, 16.0) + jitter;
                let y = f64::mul_add(f64::from(index / 32), 3.0, 16.0);
                geometry.move_to((x, y));
                geometry.line_to((x + 2.0, y));
                geometry.line_to((x + 2.0, y + 2.0));
                geometry.line_to((x, y + 2.0));
                geometry.close_path();
            }
            let elements = geometry.into_iter().collect::<Vec<_>>();
            let content = path::hash_elements(&elements, FillRule::NonZero as u64);
            Op::Path {
                local: Affine::IDENTITY,
                rule: FillRule::NonZero,
                complexity: path::Complexity::of(&elements),
                outline: super::super::prepared::Outline::Fill {
                    content,
                    elements: elements.into(),
                },
                paint: ResolvedPaint::Solid([1.0; 4]),
            }
        };
        let sample_op = make_op(0);
        let Op::Path {
            outline: super::super::prepared::Outline::Fill { elements, .. },
            ..
        } = &sample_op
        else {
            unreachable!("fill path")
        };
        let sample = path::prepare_gpu(elements, Affine::IDENTITY, (256.0, 256.0));
        let one_block = super::super::gpu_cov::block_bytes(&sample.bound);
        let arena_limit = (2 * 1024 * 1024_u64).max(one_block * 2);
        let expected_gpu = usize::try_from(arena_limit / one_block).expect("fits usize");
        let ops: Vec<Op> = (1..=expected_gpu + 2)
            .map(|i| make_op(u32::try_from(i).expect("fits u32")))
            .collect();
        let mut limits = wgpu::Limits::defaults();
        limits.max_storage_buffer_binding_size = arena_limit;
        limits.max_buffer_size = arena_limit;
        let mut retained = ContentData::new(cherenkov::Picture::record(|_| {}));
        retained.storage.retain_gpu_paths(&ops);
        let mut caches: Vec<Realization<Emission>> =
            (0..ops.len()).map(|_| Realization::default()).collect();
        let (mut frame, mut anchors, mut raster) = (
            Frame::default(),
            AnchorScratch::default(),
            path::EmitScratch::new(),
        );
        let mut lowering = Lowering::new(
            &mut frame,
            (256, 256),
            &mut anchors,
            &mut raster,
            Some(CoverageLimit::new(&limits)),
        );
        lowering.begin_pass(Target::Part(0), None);
        for (i, op) in ops.iter().enumerate() {
            lowering
                .leaf(
                    (i, op),
                    None,
                    &mut caches[i],
                    &mut retained.storage,
                    &glyphs,
                    &cherenkov::DisplayList::default(),
                )
                .expect("capped automatic lowering succeeds");
        }
        let gpu_blocks: Vec<u64> = lowering
            .pending
            .iter()
            .filter_map(|task| match task {
                PendingRaster::GpuPath { draw, .. } => {
                    Some(super::super::gpu_cov::block_bytes(&draw.path.bound))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            gpu_blocks.len(),
            expected_gpu,
            "paths fit up to the cumulative arena cap"
        );
        assert!(gpu_blocks.iter().sum::<u64>() <= arena_limit);
        assert_eq!(lowering.paths_rasterized(), 2, "rest fall back to CPU");
    }

    #[test]
    fn cached_margin_preserves_exact_transform_results() {
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (64, 64),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        let transforms = [
            Affine::IDENTITY,
            Affine::scale_non_uniform(2.0, 3.0),
            Affine::rotate(0.7),
            Affine::new([1.0, 0.2, -0.3, 2.0, 4.0, 5.0]),
            Affine::new([-0.0, 0.0, 0.0, -0.0, 0.0, 0.0]),
            Affine::new([f64::MIN_POSITIVE, 0.0, 0.0, 1.0, 0.0, 0.0]),
            Affine::new([f64::INFINITY, 0.0, 0.0, 1.0, 0.0, 0.0]),
            Affine::new([f64::NAN, 0.0, 0.0, f64::NAN, 0.0, 0.0]),
        ];
        for transform in transforms.into_iter().cycle().take(24) {
            let expected = aa_margin(transform).to_bits();
            assert_eq!(lowering.margin(transform).to_bits(), expected);
            assert_eq!(lowering.margin(transform).to_bits(), expected);
            let [a, b, c, d, _, _] = transform.as_coeffs();
            let translated = Affine::new([a, b, c, d, 123.0, -456.0]);
            assert_eq!(lowering.margin(translated).to_bits(), expected);
        }
    }

    #[test]
    fn short_gradients_join_an_open_long_gradient_range() {
        let gradient = |stops: u32| {
            let mut instance = Instance::new(KIND_FILL);
            instance.meta[1] = PAINT_LINEAR;
            instance.meta[3] = stops;
            instance
        };
        let image = {
            let mut instance = Instance::new(KIND_FILL);
            instance.meta[1] = PAINT_IMAGE;
            instance
        };
        let mut open = ShaderVariant::Simple;
        let mut ranges = 0;
        for instance in [2, 128, 8, 9, 2].map(gradient) {
            let variant = variant_after(open, &instance, &[]);
            ranges += usize::from(variant != open);
            open = variant;
        }
        assert_eq!((open, ranges), (ShaderVariant::LongGradient, 2));
        assert_eq!(variant_after(open, &image, &[]), ShaderVariant::Full);
        assert_eq!(
            variant_after(ShaderVariant::Full, &gradient(2), &[]),
            ShaderVariant::Gradient
        );
        let mut clipped_gradient = gradient(2);
        clipped_gradient.meta[3] |= FLAG_HAS_CLIP << 24;
        assert_eq!(
            variant_after(ShaderVariant::Full, &clipped_gradient, &[]),
            ShaderVariant::Full
        );
    }

    #[test]
    fn large_opacity_groups_detect_adjacent_and_distant_overlaps() {
        let mut instances: Vec<_> = (0_u16..300)
            .map(|index| {
                let mut instance = Instance::new(KIND_SPAN);
                let x = f32::from(index) * 2.0;
                instance.bounds = [x, 0.0, x + 1.0, 1.0];
                instance
            })
            .collect();
        assert!(bboxes_disjoint(&instances));
        let last = instances[299].bounds;
        instances[299].bounds = instances[0].bounds;
        assert!(!bboxes_disjoint(&instances));
        instances[299].bounds = last;
        let within_prefix = instances[15].bounds;
        instances[15].bounds = instances[0].bounds;
        assert!(!bboxes_disjoint(&instances));
        instances[15].bounds = within_prefix;
        instances[1].bounds = instances[0].bounds;
        assert!(!bboxes_disjoint(&instances));
    }

    /// An adapter plus device, or `None` where no GPU exists.
    fn device_and_queue() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
            .into_iter()
            .next()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn draw(
        lowering: &mut Lowering<'_>,
        command: &cherenkov::Command,
        glyphs: &GlyphContext<'_>,
    ) -> Result<(), RenderError> {
        use cherenkov::lowering::Compiler as _;
        let mut pending = Vec::new();
        let mut compiler = super::super::prepared::Lowerer {
            fonts: glyphs.fonts,
            images: glyphs.images,
            pending: &mut pending,
        };
        let mut ops = Vec::new();
        compiler.draw(command, Affine::IDENTITY, &mut ops)?;
        let mut geometry = GeometryCache::default();
        for op in ops {
            lowering.realize(
                &op,
                None,
                glyphs,
                &cherenkov::DisplayList::default(),
                &mut geometry,
            )?;
        }
        Ok(())
    }

    #[test]
    fn sharp_fill_specialization_requires_two_sharp_rectangles() {
        let mut stops = Vec::new();
        let mut fill = Instance::new(KIND_FILL);
        fill.shape = Shape::rect([8.0, 6.0]);
        fill.meta[1] = PAINT_SOLID;
        let inv = affine(Affine::IDENTITY);
        fill.set_clip_stop(push_clip_stops(&mut stops, inv, fill.shape));
        fill.meta[3] = FLAG_HAS_CLIP << 24;
        assert_eq!(variant_of(&fill, &stops), ShaderVariant::Glyph);
        fill.shape.radii[1] = 1.0;
        assert_eq!(variant_of(&fill, &stops), ShaderVariant::Full);
        fill.set_clip_stop(push_clip_stops(&mut stops, inv, fill.shape));
        fill.shape.radii[1] = 0.0;
        assert_eq!(variant_of(&fill, &stops), ShaderVariant::Full);
    }

    #[test]
    fn sharp_clip_specializes_only_source_over_composites() {
        let mut stops = Vec::new();
        let mut span = Instance::new(KIND_SPAN);
        span.meta[1] = PAINT_TEXTURE;
        assert_eq!(variant_of(&span, &stops), ShaderVariant::Composite);
        let mut shape = Shape::rect([10.0, 8.0]);
        let inv = affine(Affine::skew(0.25, 0.0));
        span.set_clip_stop(push_clip_stops(&mut stops, inv, shape));
        for flags in [
            0,
            FLAG_TEX_SRGB,
            FLAG_BLEND_SRC,
            FLAG_TEX_SRGB | FLAG_BLEND_SRC,
        ] {
            span.meta[3] = (flags | FLAG_HAS_CLIP) << 24;
            assert_eq!(variant_of(&span, &stops), ShaderVariant::ClippedComposite);
        }
        span.meta[3] |= FLAG_HAS_MASK << 24;
        assert_eq!(variant_of(&span, &stops), ShaderVariant::Full);
        span.meta[3] = (FLAG_HAS_CLIP << 24)
            | (blend_code(cherenkov::BlendMode::Multiply) << BLEND_CODE_SHIFT);
        assert_eq!(variant_of(&span, &stops), ShaderVariant::Full);
        shape.radii[2] = 2.0;
        span.set_clip_stop(push_clip_stops(&mut stops, inv, shape));
        span.meta[3] = FLAG_HAS_CLIP << 24;
        assert_eq!(variant_of(&span, &stops), ShaderVariant::Full);
    }

    /// An isolated group's composite quad is a `KIND_SPAN`: full coverage
    /// over its device-space region, not an SDF edge that would half-cover
    /// the rim texels.
    #[test]
    fn a_composite_is_a_full_coverage_span() {
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (64, 64),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering.begin_pass(Target::Part(0), None);
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let prefix = cherenkov::Command::Fill {
            shape: ShapeData::Rect(Rect::new(0.0, 0.0, 2.0, 2.0)),
            paint: cherenkov::Paint::Solid(WorkingColor::new([0.0, 1.0, 0.0, 1.0])),
        };
        draw(&mut lowering, &prefix, &glyphs).expect("prefix");
        let mut calls = 0;
        // Two overlapping rects defeat the pass-through speculation, so
        // the group really isolates into a scratch and composites back.
        lowering
            .isolate(
                None,
                None,
                0.5,
                cherenkov::BlendMode::Normal,
                cherenkov::BlendSpace::Linear,
                |s, g| {
                    calls += 1;
                    draw(
                        s,
                        &cherenkov::Command::Fill {
                            shape: ShapeData::Rect(Rect::new(4.0, 4.0, 20.0, 20.0)),
                            paint: cherenkov::Paint::Solid(WorkingColor::new([1.0, 0.0, 0.0, 1.0])),
                        },
                        g,
                    )?;
                    draw(
                        s,
                        &cherenkov::Command::Fill {
                            shape: ShapeData::Rect(Rect::new(12.0, 12.0, 28.0, 28.0)),
                            paint: cherenkov::Paint::Solid(WorkingColor::new([0.0, 0.0, 1.0, 1.0])),
                        },
                        g,
                    )
                },
                &glyphs,
            )
            .expect("isolate");
        assert_eq!(calls, 1, "promote the speculative output without replay");
        draw(&mut lowering, &prefix, &glyphs).expect("suffix");
        lowering.finish_pass();
        assert_eq!(frame.passes.len(), 3);
        assert_eq!(frame.passes[0].target, Target::Part(0));
        assert_eq!(frame.passes[0].ranges[0].instances, 0..1);
        assert_eq!(frame.passes[1].target, Target::Scratch(0));
        assert_eq!(frame.passes[1].ranges[0].instances, 1..3);
        assert_eq!(frame.passes[2].target, Target::Part(0));
        assert_eq!(frame.passes[2].ranges[0].instances, 3..4);
        assert_eq!(frame.passes[2].ranges[1].instances, 4..5);
        let composite = frame
            .instances
            .iter()
            .find(|i| i.meta[1] == PAINT_TEXTURE)
            .expect("the composite instance");
        assert_eq!(composite.meta[0], KIND_SPAN, "composites are spans");
    }

    fn one_rect_body(s: &mut Lowering<'_>, g: &GlyphContext<'_>) -> Result<(), RenderError> {
        draw(
            s,
            &cherenkov::Command::Fill {
                shape: ShapeData::Rect(Rect::new(4.0, 4.0, 20.0, 20.0)),
                paint: cherenkov::Paint::Solid(WorkingColor::new([1.0, 0.0, 0.0, 1.0])),
            },
            g,
        )
    }

    /// A destructive blend composites over the whole clip (or parent),
    /// not the tight region of the layer's content.
    #[test]
    fn destructive_composite_covers_the_whole_parent() {
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (64, 64),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering.begin_pass(Target::Part(0), None);
        lowering
            .isolate(
                None,
                None,
                1.0,
                cherenkov::BlendMode::Clear,
                cherenkov::BlendSpace::Linear,
                |s, g| one_rect_body(s, g),
                &glyphs,
            )
            .expect("destructive isolate");
        lowering
            .isolate(
                None,
                None,
                1.0,
                cherenkov::BlendMode::Multiply,
                cherenkov::BlendSpace::Linear,
                |s, g| one_rect_body(s, g),
                &glyphs,
            )
            .expect("tight isolate");
        lowering.finish_pass();
        let scratch: Vec<_> = frame
            .passes
            .iter()
            .filter(|p| matches!(p.target, Target::Scratch(_)))
            .map(|p| p.region)
            .collect();
        assert_eq!(scratch, vec![[0, 0, 64, 64], [1, 1, 22, 22]]);
        let composites: Vec<_> = frame
            .instances
            .iter()
            .filter(|i| i.meta[1] == PAINT_TEXTURE)
            .map(|i| i.bounds)
            .collect();
        // Composite bounds are whole texels: the parent's extent and the
        // scratch region, both integer-valued.
        assert_eq!(
            composites[0].map(f32::to_bits),
            [0.0_f32, 0.0, 64.0, 64.0].map(f32::to_bits),
            "the destructive composite covers the whole parent"
        );
        assert_eq!(
            composites[1].map(f32::to_bits),
            [1.0_f32, 1.0, 23.0, 23.0].map(f32::to_bits),
            "the multiply composite keeps the tight region"
        );
    }

    /// A clipped destructive composite covers the padded clip rect and
    /// carries the clip on the composite instance.
    #[test]
    fn destructive_composite_is_bounded_by_the_clip() {
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let clip = DeviceClip {
            inv: Affine::translate(Vec2::new(-20.0, -20.0)),
            shape: Shape::rect([10.0, 10.0]),
            aligned_rect: Some(Rect::new(10.0, 10.0, 30.0, 30.0)),
            mask: None,
        };
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (64, 64),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering.begin_pass(Target::Part(0), None);
        lowering
            .isolate(
                Some(clip),
                None,
                1.0,
                cherenkov::BlendMode::DestAtop,
                cherenkov::BlendSpace::Linear,
                |s, g| one_rect_body(s, g),
                &glyphs,
            )
            .expect("clipped destructive isolate");
        lowering.finish_pass();
        let scratch = frame
            .passes
            .iter()
            .find(|p| matches!(p.target, Target::Scratch(_)))
            .expect("scratch pass");
        assert_eq!(scratch.region, [9, 9, 22, 22]);
        let composite = frame
            .instances
            .iter()
            .find(|i| i.meta[1] == PAINT_TEXTURE)
            .expect("the composite instance");
        // The clip rect padded by a whole texel: integer-valued.
        assert_eq!(
            composite.bounds.map(f32::to_bits),
            [9.0_f32, 9.0, 31.0, 31.0].map(f32::to_bits)
        );
        assert_ne!(
            composite.meta[3] & (FLAG_HAS_CLIP << 24),
            0,
            "the composite carries the effective clip"
        );
    }

    #[test]
    fn is_destructive_lists_the_six_operators() {
        use cherenkov::BlendMode as B;
        let all = [
            B::Normal,
            B::Multiply,
            B::Screen,
            B::Overlay,
            B::Darken,
            B::Lighten,
            B::ColorDodge,
            B::ColorBurn,
            B::HardLight,
            B::SoftLight,
            B::Difference,
            B::Exclusion,
            B::Hue,
            B::Saturation,
            B::Color,
            B::Luminosity,
            B::Clear,
            B::Src,
            B::Dst,
            B::DestOver,
            B::SrcIn,
            B::DestIn,
            B::SrcOut,
            B::DestOut,
            B::SrcAtop,
            B::DestAtop,
            B::Xor,
            B::PlusLighter,
        ];
        let destructive: Vec<_> = all.into_iter().filter(|b| b.is_destructive()).collect();
        assert_eq!(
            destructive,
            [
                B::Clear,
                B::Src,
                B::SrcIn,
                B::DestIn,
                B::SrcOut,
                B::DestAtop
            ]
        );
    }

    /// A shadow whose negative spread collapses the shape's box emits no
    /// quad — a zero-area shape casts nothing.
    #[test]
    fn a_collapsed_shadow_emits_no_quads() {
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (64, 64),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        // Half extents [20, 5]: a spread of -20 inverts both.
        let bar = ShapeData::Rect(kurbo::Rect::new(20.0, 20.0, 60.0, 30.0));
        let collapsed =
            cherenkov::Shadow::new(2.0, WorkingColor::new([0.0, 0.0, 0.0, 1.0])).spread(-20.0);
        draw(
            &mut lowering,
            &cherenkov::Command::Shadow {
                shape: bar.clone(),
                shadow: collapsed,
            },
            &glyphs,
        )
        .expect("collapsed shadow is not an error");
        assert!(
            lowering.frame.instances.is_empty(),
            "a collapsed box emits no quad"
        );
        // A milder negative spread that leaves the box positive still
        // emits — and its radii clamp at zero rather than going negative.
        let shrunk =
            cherenkov::Shadow::new(2.0, WorkingColor::new([0.0, 0.0, 0.0, 1.0])).spread(-4.0);
        draw(
            &mut lowering,
            &cherenkov::Command::Shadow {
                shape: bar,
                shadow: shrunk,
            },
            &glyphs,
        )
        .expect("shadow");
        assert_eq!(lowering.frame.instances.len(), 1);
        let inst = &lowering.frame.instances[0];
        assert!(inst.bounds[2] > inst.bounds[0] && inst.bounds[3] > inst.bounds[1]);
        if inst.params[0] == 0.0 {
            assert!(inst.shape.half.iter().all(|h| *h >= 0.0));
            assert!(matches!(
                lowering.pending.first(),
                Some(glyph::PendingRaster::ShadowMask {
                    key: glyph::ShadowMaskKey { ex, ey, .. },
                    ..
                }) if *ex > 0 && *ey > 0
            ));
        } else {
            assert!(inst.shape.half.iter().all(|h| *h > 0.0));
        }
        assert!(inst.shape.radii.iter().all(|r| *r >= 0.0));
    }

    /// The strip tests' rects have integer coordinates, so every area and
    /// every sum of areas is exact and they compare bits.
    fn area(r: Rect) -> f64 {
        r.width() * r.height()
    }

    fn disjoint(strips: &[Rect]) -> bool {
        strips.iter().enumerate().all(|(i, a)| {
            strips[i + 1..].iter().all(|b| {
                let i = a.intersect(*b);
                !(i.width() > 0.0 && i.height() > 0.0)
            })
        })
    }

    fn inside(strips: &[Rect], b: Rect) -> bool {
        strips.iter().all(|r| r.intersect(b) == *r)
    }

    #[expect(clippy::suboptimal_flops, reason = "integer-valued geometry is exact")]
    #[test]
    fn cover_strips_full_cover() {
        let b = Rect::new(-20.0, -20.0, 20.0, 20.0);
        let c = Cover {
            wide: Rect::new(-15.0, -5.0, 15.0, 5.0),
            tall: Rect::new(-5.0, -15.0, 5.0, 15.0),
        };
        let strips: Vec<Rect> = cover_strips(b, c).collect();
        assert_eq!(strips.len(), 8);
        assert!(disjoint(&strips));
        assert!(inside(&strips, b));
        let total: f64 = strips.iter().map(|r| area(*r)).sum();
        assert_eq!(
            total.to_bits(),
            (1600.0_f64 - (30.0 * 10.0 + 10.0 * 30.0 - 10.0 * 10.0)).to_bits()
        );
    }

    #[test]
    fn cover_strips_one_empty_box() {
        let b = Rect::new(-20.0, -20.0, 20.0, 20.0);
        let c = Cover {
            wide: Rect::new(-15.0, -5.0, 15.0, 5.0),
            tall: Rect::new(-5.0, 0.0, 5.0, 0.0),
        };
        let strips: Vec<Rect> = cover_strips(b, c).collect();
        assert_eq!(strips.len(), 4);
        assert!(disjoint(&strips));
        assert!(inside(&strips, b));
        let total: f64 = strips.iter().map(|r| area(*r)).sum();
        assert_eq!(total.to_bits(), (1600.0_f64 - 300.0).to_bits());
    }

    #[test]
    fn cover_strips_both_empty() {
        let b = Rect::new(-20.0, -20.0, 20.0, 20.0);
        let c = Cover {
            wide: Rect::ZERO,
            tall: Rect::new(0.0, -5.0, 0.0, 5.0),
        };
        let strips: Vec<Rect> = cover_strips(b, c).collect();
        assert_eq!(strips, vec![b]);
    }

    #[test]
    fn cover_strips_clips_to_b() {
        let b = Rect::new(-20.0, -20.0, 20.0, 20.0);
        let c = Cover {
            wide: Rect::new(-15.0, -5.0, 40.0, 5.0),
            tall: Rect::new(-5.0, -40.0, 5.0, 15.0),
        };
        let strips: Vec<Rect> = cover_strips(b, c).collect();
        assert!(disjoint(&strips));
        assert!(inside(&strips, b));
        let covered = area(c.wide.intersect(b)) + area(c.tall.intersect(b))
            - area(c.wide.intersect(b).intersect(c.tall.intersect(b)));
        let total: f64 = strips.iter().map(|r| area(*r)).sum();
        assert_eq!(total.to_bits(), (area(b) - covered).to_bits());
    }

    fn sorted(clusters: Vec<Cluster>) -> Vec<([u32; 4], Vec<u32>)> {
        let mut out: Vec<_> = clusters
            .into_iter()
            .map(|c| {
                let mut members = c.members;
                members.sort_unstable();
                (c.bbox, members)
            })
            .collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn cluster_overlapping_rects_always_merge() {
        let rects = [[0, 0, 10, 10], [5, 5, 10, 10], [8, 2, 4, 4]];
        let merged = sorted(cluster(&rects, 0));
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].0, [0, 0, 15, 15]);
        assert_eq!(merged[0].1, vec![0, 1, 2]);
    }

    #[test]
    fn cluster_touching_rects_always_merge() {
        let rects = [[0, 0, 10, 10], [10, 0, 10, 10]];
        let merged = cluster(&rects, 0);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].bbox, [0, 0, 20, 10]);
    }

    #[test]
    fn cluster_far_rects_stay_apart() {
        let rects = [[0, 0, 10, 10], [1000, 1000, 10, 10]];
        assert_eq!(cluster(&rects, OVERHEAD_PX).len(), 2);
    }

    #[test]
    fn cluster_waste_gate_is_strictly_less() {
        // Two 10x10 rects 10px apart: bbox 30x10 = 300, waste = 100.
        let rects = [[0, 0, 10, 10], [20, 0, 10, 10]];
        assert_eq!(cluster(&rects, 100).len(), 2);
        let merged = cluster(&rects, 101);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].bbox, [0, 0, 30, 10]);
    }

    #[test]
    fn cluster_is_order_independent() {
        let rects = [
            [0, 0, 10, 10],
            [500, 0, 10, 10],
            [4, 4, 10, 10],
            [504, 4, 10, 10],
            [2000, 2000, 5, 5],
        ];
        let mut rev = rects;
        rev.reverse();
        let a = sorted(cluster(&rects, 50));
        let b = sorted(cluster(&rev, 50));
        let mut b_sorted = b;
        for (_, members) in &mut b_sorted {
            for m in members.iter_mut() {
                #[expect(clippy::cast_possible_truncation, reason = "test member count")]
                let n = rects.len() as u32;
                *m = n - 1 - *m;
            }
            members.sort_unstable();
        }
        b_sorted.sort_unstable();
        assert_eq!(a, b_sorted);
    }

    #[test]
    fn cluster_member_cap_forces_union() {
        #[expect(clippy::cast_possible_truncation, reason = "the member cap fits u32")]
        let rects: Vec<[u32; 4]> = (0..=MAX_CLUSTER_MEMBERS as u32)
            .map(|i| [i * 10_000, 0, 10, 10])
            .collect();
        let merged = cluster(&rects, 0);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].members.len(), MAX_CLUSTER_MEMBERS + 1);
    }

    #[test]
    fn cluster_chain_merges_through_bridges() {
        // a--b overlap, then ab--c merges within overhead (waste 50).
        let rects = [[0, 0, 10, 10], [5, 0, 10, 10], [20, 0, 10, 10]];
        let merged = cluster(&rects, 60);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].bbox, [0, 0, 30, 10]);
    }

    /// A plan of `promoted` paint-order layers and `trailing` — the
    /// placement internals the walk reads are only the layer ids.
    fn plan(promoted: &[LayerId], trailing: bool) -> crate::render::planes::Plan {
        crate::render::planes::Plan {
            planes: promoted
                .iter()
                .map(|&layer| crate::render::planes::Placement {
                    raster: Affine::IDENTITY,
                    source: crate::render::planes::Source::Frame,
                    layer,
                    size: (8, 8),
                    opacity: 1.0,
                    path: Vec::new(),
                })
                .collect(),
            unplaced: Vec::new(),
            rejected: Vec::new(),
            trailing,
        }
    }

    /// A promoted layer the plan opens a part after ends the engine part
    /// it sits in: layers painted before it draw into part 0, layers
    /// after it into a transparent part 1, and its own content is left
    /// to its plane.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verify emitted parts and color ranges against the same promotion matrix"
    )]
    fn a_promoted_layer_splits_the_surface_into_parts() {
        use cherenkov::testing::LayerOp;
        use cherenkov::{Draw as _, Picture, SurfaceTree};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let (below, video, above) = (LayerId::new(1), LayerId::new(2), LayerId::new(3));
        let mut tree = SurfaceTree::new();
        for id in [below, video, above] {
            tree.apply(LayerOp::Create(id));
            tree.apply(LayerOp::Push {
                parent: tree.root(),
                child: id,
            });
        }
        let rect = |x: f64| {
            ContentData::new(Picture::record(|c| {
                c.fill(
                    Rect::new(x, 0.0, x + 8.0, 8.0),
                    WorkingColor::new([if x > 0.0 { 2.0 } else { 1.0 }, 1.0, 1.0, 1.0]),
                );
            }))
        };
        let lower = |plan: &crate::render::planes::Plan| {
            let mut caches: FxHashMap<LayerId, ContentData> =
                [(below, rect(0.0)), (above, rect(16.0))]
                    .into_iter()
                    .collect();
            let fonts = FxHashMap::default();
            let images = FxHashMap::default();
            let bitmaps = FxHashMap::default();
            let glyphs = GlyphContext {
                atlas: &atlas,
                live_stamp: atlas.live_stamp(),
                fonts: &fonts,
                images: &images,
                bitmaps: &bitmaps,
                content: &FxHashMap::default(),
            };
            let mut frame = Frame::default();
            let mut anchor_scratch = AnchorScratch::default();
            let mut raster_scratch = path::EmitScratch::new();
            let mut lowering = Lowering::new(
                &mut frame,
                (32, 32),
                &mut anchor_scratch,
                &mut raster_scratch,
                Some(test_limit()),
            );
            lowering
                .prepare(&mut caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
                .expect("prepared");
            lowering
                .run(
                    &tree,
                    &mut caches,
                    (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                    &glyphs,
                    &FxHashMap::default(),
                    FxHashMap::default(),
                    plan,
                )
                .expect("lowered");
            let mut ranges = Vec::new();
            super::super::content_range::parts(
                &tree,
                &mut caches,
                glyphs.images,
                glyphs.content,
                plan,
                WorkingColor::BLACK,
                &mut ranges,
            );
            assert_eq!(ranges.len(), plan.parts());
            let hdr = super::super::present::ColorRange::HighDynamicRange;
            assert_eq!(
                ranges.contains(&hdr),
                !plan.planes.iter().any(|p| p.layer == above)
            );
            if ranges.len() > 1 {
                assert_ne!(
                    ranges[0], hdr,
                    "the HDR layer belongs above the video plane"
                );
            }
            frame
                .passes
                .iter()
                .map(|p| (p.target, p.clear, p.ranges.len()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lower(&plan(&[], false)),
            [(Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 1)]
        );
        assert_eq!(
            lower(&plan(&[video], true)),
            [
                (Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 1),
                (Target::Part(1), Some([0.0; 4]), 1),
            ]
        );
        // Nothing painted after the promoted layer opens no part: the
        // plan counts one, so the walk must emit one.
        assert_eq!(
            lower(&plan(&[above], false)),
            [(Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 1)]
        );
        // Two promoted layers with the second painted last: the
        // separator part between them still opens, nothing after it.
        // Recorded pixels on the second plane are captured separately,
        // so the separator has no engine draws.
        assert_eq!(
            lower(&plan(&[video, above], false)),
            [
                (Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 1),
                (Target::Part(1), Some([0.0; 4]), 0),
            ]
        );
    }

    /// A promoted layer's own clip scopes only its children, so the part it
    /// opens starts ahead of that scope even when the clip isolates
    /// against an enclosing one.
    #[test]
    fn a_promoted_layer_opens_its_part_outside_its_own_clip() {
        use cherenkov::testing::LayerOp;
        use cherenkov::{Draw as _, Picture, SurfaceTree};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let rect = ShapeData::Rect(Rect::new(0.0, 0.0, 30.0, 30.0));
        let round = ShapeData::RoundedRect(kurbo::RoundedRect::new(0.0, 0.0, 30.0, 30.0, 4.0));
        let (holder, video, above) = (LayerId::new(1), LayerId::new(2), LayerId::new(3));
        for (outer, inner) in [
            (rect.clone(), round.clone()),
            (round.clone(), rect),
            (round.clone(), round),
        ] {
            let mut tree = SurfaceTree::new();
            for id in [holder, video, above] {
                tree.apply(LayerOp::Create(id));
            }
            tree.apply(LayerOp::Push {
                parent: tree.root(),
                child: holder,
            });
            tree.apply(LayerOp::Push {
                parent: holder,
                child: video,
            });
            tree.apply(LayerOp::Push {
                parent: tree.root(),
                child: above,
            });
            tree.apply(clip(holder, outer));
            tree.apply(clip(video, inner));
            let mut caches: FxHashMap<LayerId, ContentData> = std::iter::once((
                above,
                ContentData::new(Picture::record(|c| {
                    c.fill(Rect::new(16.0, 0.0, 24.0, 8.0), WorkingColor::WHITE);
                })),
            ))
            .collect();
            let fonts = FxHashMap::default();
            let images = FxHashMap::default();
            let bitmaps = FxHashMap::default();
            let glyphs = GlyphContext {
                atlas: &atlas,
                live_stamp: atlas.live_stamp(),
                fonts: &fonts,
                images: &images,
                bitmaps: &bitmaps,
                content: &FxHashMap::default(),
            };
            let mut frame = Frame::default();
            let mut anchor_scratch = AnchorScratch::default();
            let mut raster_scratch = path::EmitScratch::new();
            let mut lowering = Lowering::new(
                &mut frame,
                (32, 32),
                &mut anchor_scratch,
                &mut raster_scratch,
                Some(test_limit()),
            );
            lowering
                .prepare(&mut caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
                .expect("prepared");
            lowering
                .run(
                    &tree,
                    &mut caches,
                    (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                    &glyphs,
                    &FxHashMap::default(),
                    FxHashMap::default(),
                    &plan(&[video], true),
                )
                .expect("lowered");
            assert_eq!(
                frame
                    .passes
                    .iter()
                    .map(|p| (p.target, p.clear, p.ranges.len()))
                    .collect::<Vec<_>>(),
                // The clip scope over the plane's (absent) children
                // isolates, comes out empty and resumes part 1.
                [
                    (Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 0),
                    (Target::Part(1), Some([0.0; 4]), 0),
                    (Target::Part(1), None, 1),
                ]
            );
        }
    }

    /// Lowers `tree` with `contents` under a plan promoting `promoted`,
    /// or `None` where no GPU exists.
    fn lower_promoted(
        tree: &cherenkov::SurfaceTree,
        contents: impl IntoIterator<Item = (LayerId, ContentData)>,
        promoted: LayerId,
    ) -> Option<Frame> {
        let (device, _queue) = device_and_queue()?;
        let atlas = Atlas::new(&device, u64::MAX);
        let mut caches: FxHashMap<LayerId, ContentData> = contents.into_iter().collect();
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (32, 32),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering
            .prepare(&mut caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
            .expect("prepared");
        lowering
            .run(
                tree,
                &mut caches,
                (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                &glyphs,
                &FxHashMap::default(),
                FxHashMap::default(),
                &plan(&[promoted], true),
            )
            .expect("lowered");
        Some(frame)
    }

    /// An 8×8 white fill at `(x, y)`.
    fn square(x: f64, y: f64) -> ContentData {
        use cherenkov::{Draw as _, Picture};
        ContentData::new(Picture::record(|c| {
            c.fill(Rect::new(x, y, x + 8.0, y + 8.0), WorkingColor::WHITE);
        }))
    }

    /// A tree of `edges` (parent, child) over freshly created `layers`.
    fn tree_of(layers: &[LayerId], edges: &[(Option<LayerId>, LayerId)]) -> cherenkov::SurfaceTree {
        use cherenkov::testing::LayerOp;
        let mut tree = cherenkov::SurfaceTree::new();
        for &id in layers {
            tree.apply(LayerOp::Create(id));
        }
        for &(parent, child) in edges {
            let parent = parent.unwrap_or_else(|| tree.root());
            tree.apply(LayerOp::Push { parent, child });
        }
        tree
    }

    /// A promoted layer under an ancestor clip pair (#2371) splits the
    /// enclosing clip-only isolation at its part boundary instead of
    /// panicking: the scope's drawn segment composites into the part
    /// below the plane, and the reopened scope's tail composites its
    /// second segment into the part above it. The rounded-over-rect pair
    /// is the reported case; rect-over-rounded and rounded-over-rounded
    /// isolate the same way.
    #[test]
    fn a_promoted_layer_inside_an_ancestor_clip_pair_splits_the_scope() {
        let rect = ShapeData::Rect(Rect::new(0.0, 0.0, 30.0, 30.0));
        let round = ShapeData::RoundedRect(kurbo::RoundedRect::new(0.0, 0.0, 30.0, 30.0, 4.0));
        let [gp, holder, video, overlay, above] = [1, 2, 3, 4, 5].map(LayerId::new);
        for (outer, inner) in [
            (round.clone(), rect.clone()),
            (rect, round.clone()),
            (round.clone(), round),
        ] {
            let mut tree = tree_of(
                &[gp, holder, video, overlay, above],
                &[
                    (None, gp),
                    (Some(gp), holder),
                    (Some(holder), video),
                    (Some(video), overlay),
                    (None, above),
                ],
            );
            tree.apply(clip(gp, outer));
            tree.apply(clip(holder, inner));
            let Some(frame) = lower_promoted(
                &tree,
                [
                    (holder, square(0.0, 0.0)),
                    (overlay, square(8.0, 0.0)),
                    (above, square(16.0, 0.0)),
                ],
                video,
            ) else {
                return;
            };
            assert_eq!(
                frame
                    .passes
                    .iter()
                    .map(|p| (p.target, p.clear, p.ranges.len()))
                    .collect::<Vec<_>>(),
                // The holder's fill, painted below the plane, composites
                // into part 0; the overlay, painted above it, composites
                // through the reopened scope into part 1, before `above`.
                [
                    (Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 0),
                    (Target::Scratch(0), Some([0.0; 4]), 1),
                    (Target::Part(0), None, 1),
                    (Target::Part(1), Some([0.0; 4]), 0),
                    (Target::Scratch(0), Some([0.0; 4]), 1),
                    (Target::Part(1), None, 2),
                ]
            );
        }
    }

    /// A clip merged in place between two split scopes narrows the
    /// clip the inner scope opened under past the outer scope's own
    /// clip: the reopened inner scope composites under that merged clip,
    /// and the walk resumes under it once the inner scope closes.
    #[test]
    fn a_split_scope_reopens_under_the_clip_merged_before_it() {
        let rounded = |inset: f64| {
            ShapeData::RoundedRect(kurbo::RoundedRect::new(
                inset,
                inset,
                32.0 - inset,
                32.0 - inset,
                4.0,
            ))
        };
        let [gp, holder, mid, inner, video, overlay, tail, above] =
            [1, 2, 3, 4, 5, 6, 7, 8].map(LayerId::new);
        let mut tree = tree_of(
            &[gp, holder, mid, inner, video, overlay, tail, above],
            &[
                (None, gp),
                (Some(gp), holder),
                (Some(holder), mid),
                (Some(mid), inner),
                (Some(inner), video),
                (Some(video), overlay),
                (Some(mid), tail),
                (None, above),
            ],
        );
        // `holder` isolates against `gp`; `mid` merges into `holder`'s
        // rect in place; `inner` isolates against the merged rect.
        tree.apply(clip(gp, rounded(0.0)));
        tree.apply(clip(
            holder,
            ShapeData::Rect(Rect::new(0.0, 0.0, 32.0, 32.0)),
        ));
        tree.apply(clip(mid, ShapeData::Rect(Rect::new(2.0, 2.0, 30.0, 30.0))));
        tree.apply(clip(inner, rounded(4.0)));
        let Some(frame) = lower_promoted(
            &tree,
            [
                (mid, square(4.0, 4.0)),
                (inner, square(12.0, 4.0)),
                (overlay, square(4.0, 12.0)),
                // Crosses the merged rect clip edge (`x0 = 2.0`) so the clip is
                // active rather than stripped as redundant for an interior leaf.
                (tail, square(1.0, 12.0)),
                (above, square(20.0, 20.0)),
            ],
            video,
        ) else {
            return;
        };
        // Everything drawn into `holder`'s scratch draws under the merged
        // rect: `mid`'s fill, `inner`'s composites on either side of the
        // plane, and `tail`'s fill after it.
        let clips = frame
            .passes
            .iter()
            .filter(|p| p.target == Target::Scratch(0))
            .flat_map(|p| &p.ranges)
            .flat_map(|r| &frame.instances[r.instances.start as usize..r.instances.end as usize])
            .map(|inst| {
                let (clip_inv, clip) =
                    crate::render::instance::read_clip_stops(&frame.stops, inst.clip_stop());
                (clip_inv, bytemuck::bytes_of(&clip).to_vec())
            })
            .collect::<Vec<_>>();
        assert_eq!(clips.len(), 4);
        assert!(clips.iter().all(|clip| *clip == clips[0]), "{clips:?}");
        assert_eq!(
            frame.passes.iter().map(|p| p.target).collect::<Vec<_>>(),
            [
                Target::Part(0),
                Target::Scratch(0),
                Target::Scratch(1),
                Target::Scratch(0),
                Target::Part(0),
                Target::Part(1),
                Target::Scratch(0),
                Target::Scratch(1),
                Target::Scratch(0),
                Target::Part(1),
            ]
        );
    }

    /// A layer under an ancestor clip that encloses nothing is invisible
    /// to the planner as it is to the lowering: a zero-radius circle is a
    /// clip Core Animation expresses, but `with_clip` skips the holder's
    /// whole subtree, so the video under it is never promoted and opens
    /// no part, and the layer painted above it lands in part 0.
    #[test]
    fn a_layer_under_an_empty_ancestor_clip_is_not_promoted() {
        use crate::render::planes::{self, Candidate, Source};
        use cherenkov::testing::LayerOp;
        use cherenkov::{Draw as _, Picture, SurfaceTree};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let (holder, video, above) = (LayerId::new(1), LayerId::new(2), LayerId::new(3));
        let mut tree = SurfaceTree::new();
        for id in [holder, video, above] {
            tree.apply(LayerOp::Create(id));
        }
        tree.apply(LayerOp::Push {
            parent: tree.root(),
            child: holder,
        });
        tree.apply(LayerOp::Push {
            parent: holder,
            child: video,
        });
        tree.apply(LayerOp::Push {
            parent: tree.root(),
            child: above,
        });
        tree.apply(clip(
            holder,
            ShapeData::Circle(kurbo::Circle::new((16.0, 16.0), 0.0)),
        ));
        let candidates: FxHashMap<LayerId, Candidate> = std::iter::once((
            video,
            Candidate {
                size: (8, 8),
                raster: Affine::IDENTITY,
                source: Source::Frame,
            },
        ))
        .collect();
        let ready = candidates.keys().copied().collect();
        let plan = planes::plan::<planes::Platform>(
            &tree,
            cherenkov::BlendSpace::Linear,
            &candidates,
            &ready,
        );
        assert!(plan.planes.is_empty(), "promoted: {:?}", plan.planes);
        assert_eq!(plan.parts(), 1);
        let mut caches: FxHashMap<LayerId, ContentData> = std::iter::once((
            above,
            ContentData::new(Picture::record(|c| {
                c.fill(Rect::new(16.0, 0.0, 24.0, 8.0), WorkingColor::WHITE);
            })),
        ))
        .collect();
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (32, 32),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering
            .prepare(&mut caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
            .expect("prepared");
        lowering
            .run(
                &tree,
                &mut caches,
                (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                &glyphs,
                &FxHashMap::default(),
                FxHashMap::default(),
                &plan,
            )
            .expect("lowered");
        assert_eq!(
            frame
                .passes
                .iter()
                .map(|p| (p.target, p.clear, p.ranges.len()))
                .collect::<Vec<_>>(),
            [(Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 1)]
        );
    }

    /// A promoted layer under a coordinate-remap filter splits the filter
    /// scope at its part boundary: the content beneath it is filtered into
    /// part 0, the content above it into part 1, each by its own scratch
    /// pass carrying the same filter.
    #[test]
    fn a_promoted_layer_inside_a_remap_filter_splits_the_filtered_scope() {
        use cherenkov::testing::LayerOp;
        let [holder, below, video, overlay, above] = [1, 2, 3, 4, 5].map(LayerId::new);
        let mut tree = tree_of(
            &[holder, below, video, overlay, above],
            &[
                (None, holder),
                (Some(holder), below),
                (Some(holder), video),
                (Some(holder), overlay),
                (None, above),
            ],
        );
        let filter = cherenkov::FilterId::new(7).with_coordinate_remap(true);
        tree.apply(LayerOp::Filter(holder, Some(filter)));
        let Some(frame) = lower_promoted(
            &tree,
            [
                (below, square(0.0, 0.0)),
                (overlay, square(8.0, 0.0)),
                (above, square(16.0, 0.0)),
            ],
            video,
        ) else {
            return;
        };
        assert_eq!(
            frame
                .passes
                .iter()
                .map(|p| (p.target, p.clear, p.ranges.len()))
                .collect::<Vec<_>>(),
            [
                (Target::Part(0), Some([0.0, 0.0, 0.0, 1.0]), 0),
                (Target::Scratch(0), Some([0.0; 4]), 1),
                (Target::Part(0), None, 1),
                (Target::Part(1), Some([0.0; 4]), 0),
                (Target::Scratch(0), Some([0.0; 4]), 1),
                (Target::Part(1), None, 2),
            ]
        );
        let filtered: Vec<(usize, FilterKey)> = frame
            .passes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.target == Target::Scratch(0))
            .map(|(index, _)| (index, FilterKey::Layer(7)))
            .collect();
        assert_eq!(
            frame.filters, filtered,
            "every region's scratch runs the same filter"
        );
    }

    /// A promoted layer under an isolation that is not splittable still
    /// fails the lowering: neither a translucent ancestor, a blended one
    /// nor a filter that is not a coordinate remap can straddle a part
    /// boundary.
    #[test]
    fn a_promoted_layer_inside_a_non_clip_isolation_still_panics() {
        use cherenkov::Prop;
        use cherenkov::testing::LayerOp;
        let [holder, video, above] = [1, 2, 3].map(LayerId::new);
        for style in [
            LayerOp::Filter(holder, Some(cherenkov::FilterId::new(7))),
            LayerOp::Opacity(
                holder,
                Prop {
                    target: 0.5,
                    animation: None,
                    start: None,
                },
            ),
            LayerOp::Blend(holder, cherenkov::BlendMode::Multiply),
        ] {
            let mut tree = tree_of(
                &[holder, video, above],
                &[(None, holder), (Some(holder), video), (None, above)],
            );
            tree.apply(style);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                lower_promoted(&tree, [(above, square(16.0, 0.0))], video)
            }));
            let payload = match result {
                Ok(None) => return,
                Ok(Some(_)) => panic!("a part boundary crossed an isolation that is not clip-only"),
                Err(payload) => payload,
            };
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&'static str>().copied())
                .unwrap_or_default();
            assert_eq!(
                message,
                "a promoted layer must composite at the surface level"
            );
        }
    }

    #[test]
    fn anchor_scratch_reuses_capacity_without_stale_links() {
        use cherenkov::SurfaceTree;

        fn plan(anchor: LayerId, member: LayerId) -> BackdropPlan {
            BackdropPlan {
                first: member,
                spec: cherenkov::BackdropSpec::FULL.anchor(anchor),
                union: Rect::new(0.0, 0.0, 1.0, 1.0),
                aproned: Vec::new(),
                regions: Vec::new(),
                members: FxHashMap::default(),
                next_ord: 0,
            }
        }

        let (anchor_a, anchor_b, member) =
            (LayerId::new(100), LayerId::new(101), LayerId::new(102));
        let mut tree = SurfaceTree::new();
        for id in [anchor_a, anchor_b, member] {
            tree.apply(cherenkov::testing::LayerOp::Create(id));
            tree.apply(cherenkov::testing::LayerOp::Push {
                parent: tree.root(),
                child: id,
            });
        }
        let mut frame = Frame::default();
        let mut scratch = AnchorScratch::default();
        assert_eq!(scratch.heap_bytes(), 0);
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (32, 32),
            &mut scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering.anchor_scratch.pos.insert(anchor_a, (None, 1));
        lowering.backdrops.insert(7, plan(anchor_a, member));
        lowering.anchor_scratch.members.push((7, None, 2));
        lowering
            .plan_anchors(&tree)
            .expect("the first anchor plan is valid");
        let capacity = (
            lowering.anchor_scratch.pos.capacity(),
            lowering.anchor_scratch.members.capacity(),
            lowering.anchor_scratch.links.capacity(),
        );
        assert!(lowering.anchor_scratch.heap_bytes() > 0);
        assert_eq!(lowering.anchor_scratch.links, [(anchor_a, 7)]);

        lowering.backdrops.clear();
        lowering.anchor_scratch.clear();
        lowering.anchor_scratch.pos.insert(anchor_b, (None, 1));
        lowering.backdrops.insert(8, plan(anchor_b, member));
        lowering.anchor_scratch.members.push((8, None, 2));
        lowering
            .plan_anchors(&tree)
            .expect("the second anchor plan is valid");
        assert_eq!(lowering.anchor_scratch.links, [(anchor_b, 8)]);
        assert_eq!(
            (
                lowering.anchor_scratch.pos.capacity(),
                lowering.anchor_scratch.members.capacity(),
                lowering.anchor_scratch.links.capacity(),
            ),
            capacity
        );

        lowering.backdrops.clear();
        lowering.anchor_scratch.clear();
        lowering.anchor_scratch.pos.insert(tree.root(), (None, 1));
        lowering.backdrops.insert(9, plan(tree.root(), member));
        lowering.anchor_scratch.members.push((9, None, 2));
        assert!(lowering.plan_anchors(&tree).is_err());
        assert_eq!(
            lowering.anchor_scratch.links,
            [] as [(cherenkov::LayerId, u64); 0]
        );
        assert_eq!(
            (
                lowering.anchor_scratch.pos.capacity(),
                lowering.anchor_scratch.members.capacity(),
                lowering.anchor_scratch.links.capacity(),
            ),
            capacity
        );

        lowering.backdrops.clear();
        lowering.anchor_scratch.clear();
        lowering.anchor_scratch.pos.insert(anchor_a, (None, 1));
        lowering.backdrops.insert(10, plan(anchor_a, member));
        lowering.anchor_scratch.members.push((10, None, 2));
        lowering
            .plan_anchors(&tree)
            .expect("a plan after an error has no stale links");
        assert_eq!(lowering.anchor_scratch.links, [(anchor_a, 10)]);
    }

    #[test]
    fn shadow_support_unions_draws_since_the_depths_last_clear() {
        let span = |x0: f32, y0: f32, x1: f32, y1: f32| {
            let mut inst = Instance::new(KIND_SPAN);
            inst.bounds = [x0, y0, x1, y1];
            inst
        };
        let range = |instances: Range<u32>| DrawRange {
            source: None,
            image: None,
            mask: None,
            pipeline: PipelineKind::SrcOver,
            variant: ShaderVariant::Simple,
            instances,
            gpu: None,
        };
        let pass = |target: Target, clear: Option<[f32; 4]>, ranges: Vec<DrawRange>| Pass {
            color_range: super::super::present::ColorRange::Standard,
            target,
            clear,
            ranges,
            space: cherenkov::BlendSpace::Linear,
            region: [0, 0, 64, 64],
            backdrop_copy: None,
            capture: None,
            tier_ranges: [Range::default(), Range::default()],
            has_opaque_interior: false,
            has_analytic_path: false,
            vertex_flags: 0,
            hoisted_waves: Vec::new(),
        };
        let mut frame = Frame {
            instances: vec![
                span(0.0, 0.0, 60.0, 60.0),
                span(20.0, 10.0, 24.0, 18.0),
                span(2.0, 30.0, 6.0, 34.0),
                span(50.0, 50.0, 54.0, 54.0),
            ]
            .into(),
            passes: vec![
                // A sibling scope's stale capture at the same depth; the
                // shadow's own open clears it away below.
                pass(Target::Scratch(0), Some([0.0; 4]), vec![range(0..1)]),
                // The shadow capture's transparent open and first draws.
                pass(Target::Scratch(0), Some([0.0; 4]), vec![range(1..2)]),
                // A nested scratch's draws are not members of this depth.
                pass(Target::Scratch(1), Some([0.0; 4]), vec![range(3..4)]),
                // A continued pass on the capture's depth adds more.
                pass(Target::Scratch(0), None, vec![range(2..3)]),
                // A depth whose clear admits no draws has no support.
                pass(Target::Scratch(2), Some([0.0; 4]), vec![]),
            ],
            ..Frame::default()
        };
        // Union of (20,10)-(24,18) and (2,30)-(6,34), padded by one.
        assert_eq!(shadow_support(&frame, 3), [1, 9, 24, 26]);
        assert_eq!(shadow_region(&frame, 3, [4, 8]), [0, 1, 29, 42]);
        // At pass 1 only (20,10)-(24,18) has drawn since the clear.
        assert_eq!(shadow_support(&frame, 1), [19, 9, 6, 10]);
        // The nested depth's own support sees only its own draw.
        assert_eq!(shadow_support(&frame, 2), [49, 49, 6, 6]);
        // Nothing drawn since the clear: the support is empty.
        assert_eq!(shadow_support(&frame, 4), [0, 0, 0, 0]);
        assert_eq!(shadow_region(&frame, 4, [4, 8]), [0, 0, 0, 0]);
        // A cropped capture keeps device-space draws but the convolution
        // samples local texels, including when bounds cross its edges.
        frame.passes[3].region = [1, 9, 24, 26];
        assert_eq!(shadow_support(&frame, 3), [0, 0, 24, 26]);
        frame.passes[3].region = [10, 12, 10, 10];
        assert_eq!(shadow_support(&frame, 3), [0, 0, 10, 10]);
        frame.passes[3].region = [0, 0, 64, 64];
        // A filter on a pass can grow its content past the draws'
        // bounds; its explicit region joins the union.
        frame.filters.push((3, FilterKey::Layer(7)));
        assert_eq!(shadow_support(&frame, 3), [0, 0, 64, 64]);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "self-contained filter-output scope test with local Effect stub"
    )]
    fn resolve_filter_outputs_respects_scope_extent_past_surface_size() {
        use super::super::present::ColorRange;
        use core::future::{Future, ready};
        use filtrate::{
            Effect, EffectContext, EffectInput, EffectOutput, EffectRenderResult,
            EffectSetupResult, RetainedMemory,
        };
        use wgpu::CommandEncoder;

        struct DoubleEffect;

        impl Effect for DoubleEffect {
            fn output_size(&self, input_width: u32, input_height: u32) -> (u32, u32) {
                (input_width * 2, input_height * 2)
            }

            fn setup(&mut self, _: &EffectContext<'_>) -> impl Future<Output = EffectSetupResult> {
                ready(Ok(()))
            }

            fn encode_render(
                &mut self,
                _: &EffectInput<'_>,
                _: &EffectOutput<'_>,
                _: &mut CommandEncoder,
            ) -> EffectRenderResult {
                Ok(false)
            }

            fn retained_memory(&self) -> RetainedMemory {
                RetainedMemory::default()
            }

            fn trim(&mut self) {}
        }

        let mut registry = Registry::default();
        let key = FilterKey::Layer(42);
        registry.add(key, Box::new(DoubleEffect));

        let mut draw_inst = Instance::new(KIND_SPAN);
        draw_inst.bounds = [60.0, 60.0, 72.0, 72.0];
        let mut composite_inst = Instance::new(KIND_SPAN);
        composite_inst.meta[1] = PAINT_TEXTURE;
        let mut stops = Vec::new();
        let grad_stop = push_grad_stop(&mut stops, [0.0; 4], [0.0; 4]);
        composite_inst.set_grad_stop(grad_stop);
        let mut frame = Frame {
            instances: vec![draw_inst, composite_inst].into(),
            stops,
            passes: vec![
                Pass {
                    color_range: ColorRange::Standard,
                    target: Target::Scratch(1),
                    clear: Some([0.0; 4]),
                    ranges: vec![DrawRange {
                        source: None,
                        image: None,
                        mask: None,
                        pipeline: PipelineKind::SrcOver,
                        variant: ShaderVariant::Simple,
                        instances: 0..1,
                        gpu: None,
                    }],
                    space: BlendSpace::Linear,
                    region: [0, 0, 96, 96],
                    backdrop_copy: None,
                    capture: None,
                    tier_ranges: [Range::default(), Range::default()],
                    has_opaque_interior: false,
                    has_analytic_path: false,
                    vertex_flags: 0,
                    hoisted_waves: Vec::new(),
                },
                Pass {
                    color_range: ColorRange::Standard,
                    target: Target::Scratch(0),
                    clear: None,
                    ranges: vec![DrawRange {
                        source: Some(Source::Scratch(1)),
                        image: None,
                        mask: None,
                        pipeline: PipelineKind::SrcOver,
                        variant: ShaderVariant::Simple,
                        instances: 1..2,
                        gpu: None,
                    }],
                    space: BlendSpace::Linear,
                    region: [0, 0, 96, 96],
                    backdrop_copy: None,
                    capture: None,
                    tier_ranges: [Range::default(), Range::default()],
                    has_opaque_interior: false,
                    has_analytic_path: false,
                    vertex_flags: 0,
                    hoisted_waves: Vec::new(),
                },
            ],
            filter_scopes: vec![FilterScope {
                target: Target::Scratch(1),
                passes_start: 0,
                last_pass: 0,
                filter_pass: Some(0),
                filter: Some(key),
                composite_pass: 1,
                composite_inst: 1,
                bounds: FilterScopeBounds::Tight,
                composite: FilterScopeComposite::Texture,
                needs_backdrop_copy: false,
                prior_backdrop_copy: None,
                extent: (96, 96),
            }],
            ..Frame::default()
        };

        frame
            .resolve_filter_outputs(&registry)
            .expect("valid output dimensions");
        assert_eq!(frame.passes[0].region, [59, 59, 14, 14]);
        assert_eq!(frame.filter_output_size(0), Some((28, 28)));
        assert_eq!(frame.instances[1].bounds, [59.0, 59.0, 87.0, 87.0]);
        assert_eq!(
            frame.stops[frame.instances[1].grad_stop() as usize].color[..2],
            [59.0, 59.0]
        );
    }

    fn lower_clipped_root(device: &wgpu::Device, clip_rect: Rect, content: ContentData) -> Frame {
        let atlas = Atlas::new(device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &FxHashMap::default(),
        };
        let root = LayerId::new(1);
        let mut tree = tree_of(&[root], &[(None, root)]);
        tree.apply(clip(root, ShapeData::Rect(clip_rect)));
        let mut caches: FxHashMap<LayerId, ContentData> =
            std::iter::once((root, content)).collect();
        let mut frame = Frame::default();
        let mut anchor_scratch = AnchorScratch::default();
        let mut raster_scratch = path::EmitScratch::new();
        let mut lowering = Lowering::new(
            &mut frame,
            (128, 128),
            &mut anchor_scratch,
            &mut raster_scratch,
            Some(test_limit()),
        );
        lowering
            .prepare(&mut caches, &glyphs, &cherenkov::TextLayouts::default(), 0)
            .expect("prepared");
        lowering
            .run(
                &tree,
                &mut caches,
                (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                &glyphs,
                &FxHashMap::default(),
                FxHashMap::default(),
                &plan(&[], false),
            )
            .expect("lowered");
        frame
    }

    #[test]
    fn clipped_rectangles_inside_an_opacity_group_avoid_the_full_shader() {
        use cherenkov::{Draw as _, Group, Picture};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        for transform in [Affine::IDENTITY, Affine::skew(0.2, 0.0)] {
            let clip = Rect::new(10.25, 20.5, 100.75, 100.25);
            let content = ContentData::new(Picture::record(|c| {
                c.transform(transform, |c| {
                    c.group(Group::new().opacity(0.5), |c| {
                        c.clip(clip, |c| {
                            c.fill(clip, WorkingColor::WHITE);
                            c.fill(Rect::new(20.0, 25.0, 80.0, 55.0), WorkingColor::BLACK);
                        });
                    });
                });
            }));
            let frame = lower_clipped_root(&device, Rect::new(0.0, 0.0, 128.0, 128.0), content);
            let scratch = frame
                .passes
                .iter()
                .find(|pass| matches!(pass.target, Target::Scratch(_)))
                .expect("overlapping fills require isolation");
            assert!(!scratch.ranges.is_empty());
            assert!(
                scratch
                    .ranges
                    .iter()
                    .any(|r| r.variant == ShaderVariant::Glyph)
            );
            assert!(
                scratch
                    .ranges
                    .iter()
                    .all(|r| matches!(r.variant, ShaderVariant::Glyph | ShaderVariant::Simple)),
                "{transform:?}: {:?}",
                scratch.ranges
            );
        }
    }

    #[test]
    fn redundant_rect_clip_strips_flag_and_culls_offscreen_leaves() {
        use cherenkov::{Draw as _, Picture, Shadow};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let shadow = Shadow {
            offset: kurbo::Vec2::ZERO,
            sigma: 4.0,
            spread: 0.0,
            color: WorkingColor::new([0.0, 0.0, 0.0, 0.5]),
        };
        // Full-viewport rect clip strips FLAG_HAS_CLIP (using Shadow/Simple
        // variants) and culls completely off-screen shadow + shaped leaves.
        let full_clip_content = ContentData::new(Picture::record(|c| {
            c.shadow(kurbo::RoundedRect::new(20.0, 20.0, 80.0, 80.0, 8.0), shadow);
            c.fill(
                kurbo::RoundedRect::new(20.0, 20.0, 80.0, 80.0, 8.0),
                WorkingColor::WHITE,
            );
            c.shadow(
                kurbo::RoundedRect::new(20.0, 500.0, 80.0, 560.0, 8.0),
                shadow,
            );
            c.fill(
                kurbo::RoundedRect::new(20.0, 500.0, 80.0, 560.0, 8.0),
                WorkingColor::WHITE,
            );
        }));
        let frame = lower_clipped_root(
            &device,
            Rect::new(0.0, 0.0, 128.0, 128.0),
            full_clip_content,
        );
        assert!(
            frame
                .instances
                .iter()
                .all(|inst| inst.meta[3] & (FLAG_HAS_CLIP << 24) == 0),
            "full-viewport rect clip should not set FLAG_HAS_CLIP"
        );
        assert!(
            frame
                .passes
                .iter()
                .flat_map(|p| &p.ranges)
                .all(|r| matches!(r.variant, ShaderVariant::Shadow | ShaderVariant::Simple)),
            "full-viewport rect clip should route to Shadow/Simple variants"
        );
        assert!(
            frame
                .instances
                .iter()
                .all(|inst| device_bbox(inst)[1] < 200.0),
            "off-screen shadow and fill leaves must be culled"
        );

        // Sub-viewport rect clip strips FLAG_HAS_CLIP for strictly interior
        // leaves, preserves it for straddling leaves, and culls outside leaves.
        let sub_clip_content = ContentData::new(Picture::record(|c| {
            // Each straddling leaf must roll back only its own speculative
            // emission, even with earlier clip transitions in the same pass.
            for y in [32.0, 56.0, 80.0] {
                c.fill(Rect::new(32.0, y, 48.0, y + 16.0), WorkingColor::WHITE);
                c.fill(Rect::new(8.0, y, 24.0, y + 16.0), WorkingColor::WHITE);
            }
            c.fill(Rect::new(32.0, 0.0, 48.0, 8.0), WorkingColor::WHITE);
        }));
        let sub = lower_clipped_root(
            &device,
            Rect::new(16.0, 16.0, 112.0, 112.0),
            sub_clip_content,
        );
        assert_eq!(sub.instances.len(), 6, "outside rect must be culled");
        for (index, instance) in sub.instances.iter().enumerate() {
            assert_eq!(
                instance.meta[3] & (FLAG_HAS_CLIP << 24) != 0,
                index % 2 == 1
            );
        }
        let draws = sub
            .passes
            .iter()
            .flat_map(|pass| &pass.ranges)
            .flat_map(|range| range.instances.clone());
        assert!(draws.eq(0..6), "each visible leaf must draw once in order");
    }

    #[test]
    fn shadow_tail_preserves_hdr_and_tightens_low_alpha_sdr() {
        let sdr = shadow_tail_sigmas(shadow_tail_intensity([0.0, 0.0, 0.0, 0.22]));
        assert!(
            (2.4..2.7).contains(&sdr),
            "expected tightened SDR tail sigmas for alpha=0.22, got {sdr}"
        );
        let hdr = shadow_tail_sigmas(shadow_tail_intensity([2.5, 0.5, 0.2, 0.25]));
        assert!(
            (hdr - 3.0).abs() < 1e-12,
            "HDR premultiplied channel > 1 must keep full 3.0 sigma reach, got {hdr}"
        );
        let opaque = shadow_tail_sigmas(shadow_tail_intensity([0.0, 0.0, 0.0, 1.0]));
        assert!((opaque - 3.0).abs() < 1e-12);
    }

    #[test]
    fn shadow_mask_batches_uniform_cards_and_waves_hoist_analytic_stacks() {
        use cherenkov::{Draw as _, Picture, Shadow};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let shadow = Shadow {
            offset: kurbo::Vec2::new(0.0, 3.0),
            sigma: 4.0,
            spread: 0.0,
            color: WorkingColor::new([0.0, 0.0, 0.0, 0.22]),
        };
        // Uniform circular rounded-rect shadows sample the cached 1-quadrant atlas
        // mask inside `ShaderVariant::Simple`, collapsing cards + shadows into 1 range.
        let uniform = ContentData::new(Picture::record(|c| {
            for i in 0..3 {
                let y = f64::from(i).mul_add(40.0, 10.0);
                let card = kurbo::RoundedRect::new(8.0, y, 120.0, y + 28.0, 6.0);
                c.shadow(card, shadow);
                c.fill(card, WorkingColor::WHITE);
            }
        }));
        let uniform_frame = lower_clipped_root(&device, Rect::new(0.0, 0.0, 128.0, 128.0), uniform);
        assert_eq!(
            uniform_frame.passes[0].ranges.len(),
            1,
            "cached uniform shadow masks must stay in a single Simple range"
        );
        assert_eq!(
            uniform_frame.passes[0].ranges[0].variant,
            ShaderVariant::Simple
        );

        // Asymmetric corner radii fall back to analytic `ShaderVariant::Shadow`.
        let asym = kurbo::RoundedRectRadii::new(6.0, 2.0, 6.0, 2.0);
        // 1) Disjoint cards: all hoist into a single wave.
        let disjoint = ContentData::new(Picture::record(|c| {
            for i in 0..3 {
                let y = f64::from(i).mul_add(40.0, 10.0);
                let card = kurbo::RoundedRect::new(8.0, y, 120.0, y + 28.0, asym);
                c.shadow(card, shadow);
                c.fill(card, WorkingColor::WHITE);
            }
        }));
        let frame = lower_clipped_root(&device, Rect::new(0.0, 0.0, 128.0, 128.0), disjoint);
        assert_eq!(
            frame.passes[0].hoisted_waves.len(),
            1,
            "disjoint analytic card stack must hoist into 1 wave"
        );

        // 2) Two stacked disjoint layers (k=2): partitions into 2 hoisted waves.
        let stacked = ContentData::new(Picture::record(|c| {
            for _layer in 0..2 {
                for i in 0..3 {
                    let y = f64::from(i).mul_add(40.0, 10.0);
                    let card = kurbo::RoundedRect::new(8.0, y, 120.0, y + 28.0, asym);
                    c.shadow(card, shadow);
                    c.fill(card, WorkingColor::WHITE);
                }
            }
        }));
        let stacked_frame = lower_clipped_root(&device, Rect::new(0.0, 0.0, 128.0, 128.0), stacked);
        assert_eq!(
            stacked_frame.passes[0].hoisted_waves.len(),
            2,
            "two stacked analytic card layers must partition into 2 waves"
        );

        // 3) Strictly pairwise-overlapping cards: wave hoisting gives no win and stays off.
        let overlapping = ContentData::new(Picture::record(|c| {
            for i in 0..3 {
                let y = f64::from(i).mul_add(16.0, 10.0);
                let card = kurbo::RoundedRect::new(8.0, y, 120.0, y + 28.0, asym);
                c.shadow(card, shadow);
                c.fill(card, WorkingColor::WHITE);
            }
        }));
        let overlap_frame =
            lower_clipped_root(&device, Rect::new(0.0, 0.0, 128.0, 128.0), overlapping);
        assert!(
            overlap_frame.passes[0].hoisted_waves.is_empty(),
            "strictly overlapping shadows must not hoist"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end streaming vs retained test"
    )]
    fn streaming_lowering_matches_retained_on_map_and_chart_primitives() {
        use cherenkov::{Draw as _, Picture};
        let Some((device, _queue)) = device_and_queue() else {
            return;
        };
        let make_pic = |dx: f64| {
            Picture::record(|c| {
                c.fill(
                    kurbo::Ellipse::new((40.0 + dx, 40.0), (18.0, 12.0), 0.0),
                    WorkingColor::new([0.2, 0.5, 0.8, 1.0]),
                );
                c.stroke(
                    kurbo::Line::new((10.0 + dx, 15.0), (90.0 + dx, 55.0)),
                    kurbo::Stroke::new(3.0).with_caps(kurbo::Cap::Round),
                    WorkingColor::new([0.8, 0.2, 0.3, 1.0]),
                );
                let mut poly = BezPath::new();
                poly.move_to((60.0 + dx, 60.0));
                poly.line_to((100.0 + dx, 65.0));
                poly.line_to((95.0 + dx, 105.0));
                poly.line_to((55.0 + dx, 95.0));
                poly.close_path();
                c.fill(poly, WorkingColor::new([0.3, 0.7, 0.4, 1.0]));
                let mut road = BezPath::new();
                road.move_to((12.0 + dx, 90.0));
                road.line_to((40.0 + dx, 80.0));
                road.line_to((70.0 + dx, 110.0));
                road.line_to((115.0 + dx, 95.0));
                c.stroke(
                    road,
                    kurbo::Stroke::new(2.5).with_caps(kurbo::Cap::Round),
                    WorkingColor::new([0.1, 0.2, 0.9, 1.0]),
                );
            })
        };
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let content_map = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            live_stamp: atlas.live_stamp(),
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &content_map,
        };
        let text = cherenkov::TextLayouts::default();
        let root = LayerId::new(1);
        let tree = tree_of(&[root], &[(None, root)]);
        let mut caches = FxHashMap::default();
        caches.insert(root, ContentData::new(make_pic(0.0)));

        let run_frame = |caches: &mut FxHashMap<LayerId, ContentData>| {
            let mut frame = Frame::default();
            let mut anchor_scratch = AnchorScratch::default();
            let mut raster_scratch = path::EmitScratch::new();
            let mut lowering = Lowering::new(
                &mut frame,
                (128, 128),
                &mut anchor_scratch,
                &mut raster_scratch,
                Some(test_limit()),
            );
            lowering
                .prepare(caches, &glyphs, &text, 0)
                .expect("prepared");
            lowering
                .run(
                    &tree,
                    caches,
                    (WorkingColor::BLACK, cherenkov::BlendSpace::Linear),
                    &glyphs,
                    &FxHashMap::default(),
                    FxHashMap::default(),
                    &plan(&[], false),
                )
                .expect("lowered");
            frame
        };

        let retained = run_frame(&mut caches);
        for step in [1.0, 2.0, 3.0, 0.0] {
            caches
                .get_mut(&root)
                .expect("root content")
                .replace(make_pic(step));
            let _ = run_frame(&mut caches);
        }
        assert!(
            caches[&root].stream.is_some(),
            "repeated replacements must enter direct streaming path"
        );
        let streamed = run_frame(&mut caches);
        assert_eq!(
            retained.instances.len(),
            streamed.instances.len(),
            "streamed lowering must emit the same instance count as retained lowering"
        );
        for (idx, (a, b)) in retained
            .instances
            .iter()
            .zip(&streamed.instances)
            .enumerate()
        {
            assert_eq!(a.meta, b.meta, "instance {idx} meta mismatch");
            assert_eq!(a.color, b.color, "instance {idx} color mismatch");
            for (c, (&va, &vb)) in a.bounds.iter().zip(&b.bounds).enumerate() {
                assert!(
                    (va - vb).abs() <= 1e-3,
                    "instance {idx} bounds[{c}] mismatch: retained={va} streamed={vb}"
                );
            }
        }
    }

    #[test]
    fn prepared_gpu_reuses_local_geometry_across_small_scale_drift() {
        let mut path = kurbo::BezPath::new();
        for i in 0..500 {
            let y = f64::from(i) * 0.5;
            path.move_to((0.0, y));
            path.line_to((40.0, y));
            path.line_to((40.0, y + 0.25));
            path.line_to((0.0, y + 0.25));
            path.close_path();
        }
        let stroke = kurbo::Stroke::new(2.5);
        let shape = cherenkov::ShapeData::Path {
            elements: path.elements().to_vec().into(),
            rule: FillRule::NonZero,
        };
        let op = Op::Path {
            local: Affine::IDENTITY,
            rule: FillRule::NonZero,
            outline: super::super::prepared::Outline::Stroke {
                shape: shape.clone(),
                stroke,
            },
            paint: ResolvedPaint::Solid([1.0; 4]),
            complexity: path::Complexity::of_shape(&shape),
        };
        let (device, _queue) = device_and_queue().expect("device");
        let atlas = Atlas::new(&device, u64::MAX);
        let fonts = FxHashMap::default();
        let images = FxHashMap::default();
        let bitmaps = FxHashMap::default();
        let content = FxHashMap::default();
        let glyphs = GlyphContext {
            atlas: &atlas,
            fonts: &fonts,
            images: &images,
            bitmaps: &bitmaps,
            content: &content,
            live_stamp: 0,
        };
        let mut storage = EmissionStorage::default();
        let mut first_ptr = None;
        let drift_step = 1.0 / 1_048_576.0;
        for frame_i in [0_u32, 1, 30, 149] {
            storage.retain_gpu_paths(std::slice::from_ref(&op));
            let mut frame = Frame::default();
            let mut anchors = AnchorScratch::default();
            let mut raster = path::EmitScratch::new();
            let mut lowering = Lowering::new(
                &mut frame,
                (2752, 2064),
                &mut anchors,
                &mut raster,
                Some(test_limit()),
            );
            lowering.begin_pass(Target::Part(0), None);
            let s = 5.375 * (f64::from(frame_i) + 1.0).mul_add(drift_step, 1.0);
            lowering.transform = Affine::scale(s);
            let mut cache = Realization::default();
            lowering
                .leaf(
                    (0, &op),
                    None,
                    &mut cache,
                    &mut storage,
                    &glyphs,
                    &cherenkov::DisplayList::default(),
                )
                .expect("lower gpu stroke");
            let ptr = Arc::as_ptr(&storage.gpu_paths[&0].path.strokes);
            if let Some(prev) = first_ptr {
                assert_eq!(
                    ptr, prev,
                    "frame {frame_i}: PreparedGpu must reuse local stroke records across 2^-20 drift"
                );
            } else {
                first_ptr = Some(ptr);
            }
        }
    }

    #[test]
    fn surface_pass_culls_filter_free_isolation_scratch_only() {
        let mut frame = Frame::default();
        let mut anchors = AnchorScratch::default();
        let mut raster = path::EmitScratch::new();
        let mut lowering = Lowering::new(&mut frame, (400, 300), &mut anchors, &mut raster, None);
        lowering.begin_pass(Target::Part(0), None);
        assert!(lowering.is_surface_pass());

        lowering.open_isolation(
            None,
            None,
            0.8,
            cherenkov::BlendMode::Normal,
            cherenkov::BlendSpace::SrgbEncoded,
        );
        assert!(
            lowering.is_surface_pass(),
            "filter-free unprojected isolation scratch is bounded by the viewport"
        );

        lowering.open_isolation(
            None,
            Some(LayerFilter {
                id: cherenkov::FilterId::new(1),
                transform: None,
            }),
            1.0,
            cherenkov::BlendMode::Normal,
            cherenkov::BlendSpace::Linear,
        );
        assert!(
            !lowering.is_surface_pass(),
            "filtered isolation scratch must not cull off-viewport filter apron contributors"
        );
        lowering.close_isolation();
        assert!(lowering.is_surface_pass());
        lowering.close_isolation();
        assert!(lowering.is_surface_pass());
    }

    #[test]
    fn instance_buf_reserve_hint_preserves_direct_slot_and_overflow_records_need() {
        let mut backing = vec![Instance::new(0); 8];
        let mut buf = InstanceBuf::default();
        // SAFETY: `backing` outlives the attached window and is exclusively borrowed.
        unsafe {
            buf.attach_direct(
                std::ptr::NonNull::new(backing.as_mut_ptr()).expect("non-null vec"),
                backing.len(),
            );
        }
        buf.push(Instance::new(0));
        assert!(buf.is_direct());
        assert_eq!(buf.remaining_capacity(), 7);
        assert_eq!(buf.direct_overflow_need(), 0);

        // Over-estimating via `reserve_hint` must not overflow or read back a
        // fixed-size direct slot.
        buf.reserve_hint(64);
        assert!(buf.is_direct());
        assert_eq!(buf.remaining_capacity(), 7);
        assert_eq!(buf.direct_overflow_need(), 0);

        // An exact `reserve` past direct capacity materializes into `Vec` and
        // preserves the peak needed slot count even if `len` later shrinks.
        buf.reserve(16);
        assert!(!buf.is_direct());
        assert_eq!(buf.direct_overflow_need(), 17);
        buf.truncate(1);
        assert_eq!(buf.len(), 1);
        assert_eq!(buf.direct_overflow_need(), 17);

        buf.detach_direct();
        assert_eq!(buf.direct_overflow_need(), 0);
        // Detached `reserve_hint` pre-allocates the CPU `Vec`.
        buf.reserve_hint(32);
        assert!(buf.capacity() >= 32);
    }

    #[test]
    fn emit_cached_stream_polyline_culls_before_overflowing_direct_slot() {
        let mut els = Vec::with_capacity(201);
        els.push(PathEl::MoveTo(Point::new(0.0, 50.0)));
        for i in 1..=200 {
            let x = f64::from(i) * 10.0;
            let y = if i % 2 == 0 { 40.0 } else { 60.0 };
            els.push(PathEl::LineTo(Point::new(x, y)));
        }
        let elements: Arc<[PathEl]> = els.into();
        let stroke = kurbo::Stroke::new(2.0).with_join(kurbo::Join::Miter);
        let template = Instance::new(KIND_CONVEX);
        let mut cache = Vec::new();
        let visible = Rect::new(0.0, 0.0, 200.0, 100.0);

        // Build cache entry and measure exact visible vs total piece count.
        let mut ref_buf = InstanceBuf::default();
        let _ = emit_cached_stream_polyline(
            &elements,
            &stroke,
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            true,
            1.0,
            Some(visible),
            &template,
            &mut ref_buf,
            &mut cache,
        )
        .expect("cached stream polyline");
        let total_pieces = cache[0].pieces.len();
        let visible_exact = ref_buf.len();
        assert!(
            visible_exact > 0 && visible_exact * 3 < total_pieces,
            "expected viewport culling to drop most pieces: visible={visible_exact}, total={total_pieces}"
        );

        // Exact-scale translation path with direct slot smaller than
        // `total_pieces` but large enough for `visible_exact`.
        let mut backing = vec![Instance::new(0); visible_exact + 4];
        let mut direct_buf = InstanceBuf::default();
        // SAFETY: `backing` outlives the attached window.
        unsafe {
            direct_buf.attach_direct(
                std::ptr::NonNull::new(backing.as_mut_ptr()).expect("non-null vec"),
                backing.len(),
            );
        }
        let _ = emit_cached_stream_polyline(
            &elements,
            &stroke,
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            true,
            1.0,
            Some(visible),
            &template,
            &mut direct_buf,
            &mut cache,
        )
        .expect("exact-scale cached stream polyline");
        assert!(
            direct_buf.is_direct(),
            "exact-scale culled polyline must stay direct without overflowing"
        );
        assert_eq!(direct_buf.len(), visible_exact);
        assert_eq!(direct_buf.direct_overflow_need(), 0);
        direct_buf.detach_direct();

        // Scaled axis-aligned path with direct slot smaller than `total_pieces`.
        let mut ref_scaled = InstanceBuf::default();
        let _ = emit_cached_stream_polyline(
            &elements,
            &stroke,
            [2.0, 0.0, 0.0, 2.0, 0.0, 0.0],
            true,
            2.0,
            Some(visible),
            &template,
            &mut ref_scaled,
            &mut cache,
        )
        .expect("scaled reference");
        let visible_scaled = ref_scaled.len();
        assert!(visible_scaled > 0 && visible_scaled < total_pieces);

        let mut backing_scaled = vec![Instance::new(0); visible_scaled + 4];
        // SAFETY: `backing_scaled` outlives the attached window.
        unsafe {
            direct_buf.attach_direct(
                std::ptr::NonNull::new(backing_scaled.as_mut_ptr()).expect("non-null vec"),
                backing_scaled.len(),
            );
        }
        let _ = emit_cached_stream_polyline(
            &elements,
            &stroke,
            [2.0, 0.0, 0.0, 2.0, 0.0, 0.0],
            true,
            2.0,
            Some(visible),
            &template,
            &mut direct_buf,
            &mut cache,
        )
        .expect("scaled direct cached stream polyline");
        assert!(
            direct_buf.is_direct(),
            "scaled culled polyline must stay direct without overflowing"
        );
        assert_eq!(direct_buf.len(), visible_scaled);
        assert_eq!(direct_buf.direct_overflow_need(), 0);
        direct_buf.detach_direct();
    }
}
