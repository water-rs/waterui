//! The GPU coverage compute route of issue #2543, decision S2: one set
//! of dispatches in the frame's own encoder, ahead of its raster
//! passes, in the same submission, without readback or a fence.
//!
//! The lowering leaves each routed path's curve elements, fill rule,
//! transform and an anchor instance in a [`PendingRaster::GpuPath`]
//! record. `apply_pending` joins them into this frame context, which
//! allocates one block in the coverage arena per path and accumulates
//! the per-path dispatch records and the decision-R2 bound they size
//! from. The kernels write only geometry: each block carries a count
//! word, the emitted 24-byte geometry records and the packed R8 texels.
//! The cell-buffer vertex stage joins each record to the draw's anchor
//! instance (water-rs/waterui#3081); the draw loops read each draw's
//! indirect arguments from `draws`, whose count words arrive through
//! 4-byte buffer copies.

use cherenkov::{Instant, RenderError};
use rustc_hash::FxHashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use wgpu::util::DeviceExt;

use crate::render::bindings;
use crate::render::glyph::GpuDraw;
use crate::render::instance::Instance;
use crate::render::path::stroke::{DashTable, GpuStrokeRecord};
use crate::render::path::{
    CoverageKey, GpuBound, GpuElement, GpuPath, InputCounts, InputUnit, STRIP_H,
};
use crate::render::stroke_abi::{LIST_WORDS, RECORD_WORDS, SCAN_BLOCK, SLOTS, STAGE_WORDS};
use kurbo::Affine;

/// The divisor taking the engine's GPU budget to the retained-but-undrawn
/// coverage share (water-rs/waterui#3081).
pub const BUDGET_SHARE: u64 = 8;
/// u32 words of one `GpuPath` record on the device.
const PATH_WORDS: usize = 48;
/// u32 words of `Params`.
const PARAMS_WORDS: usize = 28;
/// `Params` blocks the buffer holds, one per 256 bytes (the dynamic offset
/// stride): the main block (0), then the two dash scan operations (1..=2).
const PARAMS_BLOCKS: u64 = 3;
/// The first of the two scan operations' `Params` blocks.
const SCAN_PARAMS_BLOCK: u32 = 1;
/// Bytes between `Params` blocks.
const PARAMS_STRIDE: u32 = 256;
/// u32 words of indirect arguments per GPU draw: `draw_indirect` (4) +
/// `draw_indexed_indirect` (5) + `draw_indirect` (4) = 13.
pub const ARGS_WORDS: u32 = 13;
/// u32 words of dispatch-domain arguments in `args`.
const DISPATCH_ARGS_WORDS: u64 = 15;
/// Byte offset of the dash fragment dispatch in `args`.
const ARGS_DASH: u64 = 48;
/// u32 words of per-record scratch the dash passes keep (`dash_words`).
const DASH_RECORD_WORDS: u32 = 8;
/// u32 words of one block of the dash scans (`scan_words`).
const SCAN_BLOCK_WORDS: u32 = 4;
/// One stroke record is `RECORD_WORDS` words, the layout the kernels read.
const _: () = assert!(std::mem::size_of::<GpuStrokeRecord>() == RECORD_WORDS as usize * 4);
/// A scan block is 64 lanes of four records, the shape `stroke.wgsl` scans.
const _: () = assert!(SCAN_BLOCK == 64 * 4);
/// Byte offset of a draw's opaque-phase `draw_indirect` record.
pub const ARGS_OPAQUE: u32 = 0;
/// Byte offset of its partial-phase `draw_indexed_indirect` record.
pub const ARGS_PARTIAL: u32 = 16;
/// Byte offset of its normal-phase `draw_indirect` record.
pub const ARGS_NORMAL: u32 = 36;
/// The kernel workgroup size `coverage.wgsl` declares.
const WORKGROUP: u32 = 64;
/// Width in columns of one coverage tile (`16x4` pixels).
const TILE_W: u32 = 16;
/// Byte offset of `integrate_complex_edges`'s indirect dispatch arguments in `buffers.args`
/// (reuses `args[0..3]` once `fragment_bins` has finished).
const ARGS_COMPLEX_EDGES: u64 = 0;
/// Byte offset of `tile_solve_and_emit`'s indirect dispatch arguments in `buffers.args`.
const ARGS_TILES: u64 = 12;
/// Byte offset of `finalize_complex_pixels`'s indirect dispatch arguments in `buffers.args`.
const ARGS_COMPLEX_PIX: u64 = 24;
/// u32 words per linked-list fragment node: `next`, `packed`, `local.xy`, `local.zw` (zero-preserving unorm2x16).
const NODE_WORDS: u32 = 4;
/// u32 words per active tile record: `tile_id`, `tile_head`, `seed[4]`.
const ACTIVE_TILE_WORDS: u32 = 6;
/// u32 words per complex-pixel job: `pix_head`, `rmeta`, `seed`, `dst_or_link`.
const COMPLEX_PIX_WORDS: u32 = 4;
/// u32 words in the `Work` header before `Work::words`.
const WORK_HEADER_WORDS: u32 = 6;
/// Maximum segments per batch representable in the 24-bit node segment field.
const MAX_BATCH_SEGMENTS: u32 = 1 << 24;
/// Maximum average strip span per segment before falling back from direct
/// per-segment emission to strip-binned `bin` + `fragment_bins`.
const DIRECT_BIN_RATIO: usize = 8;
/// Maximum grid width representable in a `GpuPath` cell/span record.
const MAX_TOKEN_WIDTH: usize = 32768;
/// Maximum grid height representable in a packed 16-bit relative record
/// (leaving room for the 2-px origin guard bias).
const MAX_TOKEN_HEIGHT: usize = 65500;
/// Maximum per-axis corner device displacement (in pixels) under which a resident
/// coverage entry is replayed with an integer shift instead of re-rasterized.
/// Kept strictly below 0.25 px so quarter-pixel subpixel steps remain distinct.
const REUSE_TOL_PX: f64 = 0.24;
/// Per-batch generation scratch target when a path carries a row-slicing profile
/// under a finite GPU memory budget: keeps transient Frame-0 scratch bounded on
/// high-resolution surfaces instead of baking tens of MiB into peak footprint.
const SCRATCH_SLICE_LIMIT: u64 = 4 << 20;
/// Decision R2's hard per-batch cap on the coverage buffers' total
/// size. A path whose own bound passes it is routed to the CPU sweep
/// ([`CoverageLimit::admits`]); paths that pass it together go into
/// separate batches, and a forced path that passes it alone is generated
/// in row slices ([`GpuCoverage::draw`]).
const GPU_COV_MAX_BYTES: u64 = 256 << 20;
/// The bytes a frame binds beside its paths' rows: the `Params` blocks,
/// the dispatch arguments and the 7-word work header.
const FRAME_FIXED_BYTES: u64 =
    PARAMS_BLOCKS * (PARAMS_STRIDE as u64) + DISPATCH_ARGS_WORDS * 4 + WORK_HEADER_WORDS as u64 * 4;

/// u32 words of one packed geometry record in the arena:
/// `(x0_rel | x1_rel << 16)`, `(y0_rel | (sh-1)<<16 | int_s<<18 | int_e<<23)`,
/// and `texel_offset` (`0xffffffff` denotes a span).
const GEOMETRY_WORDS: u32 = 3;
/// u32 words of one block's header: the emitted instance count, then the
/// first instance and texel words a following row slice starts from
/// (water-rs/waterui#4108). Exact multiple of [`GEOMETRY_WORDS`].
const BLOCK_HEADER_WORDS: u32 = 3;
/// The `GpuPath` record word marking a record that continues an entry an
/// earlier batch began; the host reads it, the kernels do not.
const CONTINUES_WORD: usize = 45;
/// Byte offset of a record's `atom[4..7]` — instance count, first
/// instance, texel words — that a continuing record seeds from its
/// block's header.
const SEEDED_COUNTERS: u64 = 16;
/// Capacity of the staging buffer an in-place compaction moves live
/// blocks through, since a buffer copy cannot read and write one buffer
/// (water-rs/waterui#4108). It bounds a compaction's copy phases to the
/// moved bytes over this size, and it is the smallest suballocated
/// block the Vulkan allocation policy reserves
/// ([`crate::interop::memory_hints`]), so the bounce never takes a
/// dedicated device allocation of its own.
const BOUNCE_BYTES: u64 = 4 << 20;

/// One GPU draw of the frame: the coverage entry it replays and the
/// draw's placement shift. Block addresses resolve at `write_draw` and
/// prologue time, after any compaction has settled (water-rs/waterui#3081).
#[derive(Clone, Copy)]
struct Draw {
    /// The entry's `(content, rule, surface)` bucket.
    bucket: ContentBucket,
    /// The entry's retention key.
    key: CoverageKey,
    /// The integer translation the anchor's `shape.half` carries into
    /// the vertex-stage join: the draw's own placement offset for an
    /// unclipped entry, zero for a clipped one.
    shift: [i32; 2],
}

/// Reconstructs the full device-space raster, visible rect, integer offset,
/// and clipped flag of a `GpuDraw` from its generation-frame fields.
#[expect(
    clippy::cast_precision_loss,
    reason = "integer placement offsets fit f32 device coordinates"
)]
fn draw_device_frame(draw: &GpuDraw) -> (Affine, [f32; 4], [i32; 2], bool) {
    let gen_offset = draw.shift;
    let [xx, yx, xy, yy, tx, ty] = draw.raster.as_coeffs();
    let full_raster = Affine::new([
        xx,
        yx,
        xy,
        yy,
        tx + f64::from(gen_offset[0]),
        ty + f64::from(gen_offset[1]),
    ]);
    let [x0, y0, x1, y1] = draw.path.bound.rect;
    let (ox, oy) = (gen_offset[0] as f32, gen_offset[1] as f32);
    let full_rect = [x0 + ox, y0 + oy, x1 + ox, y1 + oy];
    (full_raster, full_rect, gen_offset, draw.path.bound.clipped)
}

type ContentBucket = (u64, u32, [u32; 2]);

struct EntrySlot {
    key: CoverageKey,
    entry: Entry,
}

/// Inline single-entry storage per `(content, rule, surface)` bucket so the
/// common single-placement-per-path case needs one 16-byte hash lookup and
/// zero heap allocations.
enum EntryBucket {
    One(EntrySlot),
    Many(Vec<EntrySlot>),
}

impl EntryBucket {
    const fn as_slice(&self) -> &[EntrySlot] {
        match self {
            Self::One(slot) => std::slice::from_ref(slot),
            Self::Many(slots) => slots.as_slice(),
        }
    }

    const fn as_mut_slice(&mut self) -> &mut [EntrySlot] {
        match self {
            Self::One(slot) => std::slice::from_mut(slot),
            Self::Many(slots) => slots.as_mut_slice(),
        }
    }

    fn push(&mut self, slot: EntrySlot) {
        match self {
            Self::One(_) => {
                let placeholder = EntrySlot {
                    key: slot.key,
                    entry: Entry {
                        base: 0,
                        texel_base: 0,
                        words: 0,
                        geometry_slots: 0,
                        record: 0,
                        slices: 0,
                        generated: false,
                        retained: false,
                        src: None,
                        last_used: 0,
                        clipped: false,
                        origin: [0.0; 2],
                        full_raster: Affine::IDENTITY,
                        full_rect: [0.0; 4],
                        gen_offset: [0; 2],
                    },
                };
                let Self::One(first) = std::mem::replace(self, Self::One(placeholder)) else {
                    unreachable!();
                };
                *self = Self::Many(vec![first, slot]);
            }
            Self::Many(slots) => slots.push(slot),
        }
    }

    fn remove_key(&mut self, key: &CoverageKey) -> (Option<Entry>, bool) {
        match self {
            Self::One(slot) => {
                if slot.key == *key {
                    (Some(slot.entry), true)
                } else {
                    (None, false)
                }
            }
            Self::Many(slots) => {
                let Some(pos) = slots.iter().position(|s| s.key == *key) else {
                    return (None, false);
                };
                let removed = slots.swap_remove(pos).entry;
                if slots.len() == 1 {
                    let only = slots.pop().expect("len == 1");
                    *self = Self::One(only);
                    (Some(removed), false)
                } else {
                    (Some(removed), slots.is_empty())
                }
            }
        }
    }
}

/// Retained coverage entry map indexed by `(content, rule, surface)` for O(1)
/// exact-key and sub-pixel transform reuse in a single hash table.
struct EntryTable {
    map: FxHashMap<ContentBucket, EntryBucket>,
    count: usize,
}

impl EntryTable {
    fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            count: 0,
        }
    }

    const fn len(&self) -> usize {
        self.count
    }

    const fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn clear(&mut self) {
        self.map.clear();
        self.count = 0;
    }

    fn capacity_bytes(&self) -> usize {
        self.map.capacity() * std::mem::size_of::<(ContentBucket, EntryBucket)>()
    }

    fn get_in_bucket(&self, bucket: ContentBucket, key: &CoverageKey) -> Option<&Entry> {
        let slots = self.map.get(&bucket)?.as_slice();
        slots.iter().find(|s| s.key == *key).map(|s| &s.entry)
    }

    fn get_in_bucket_mut(
        &mut self,
        bucket: ContentBucket,
        key: &CoverageKey,
    ) -> Option<&mut Entry> {
        let slots = self.map.get_mut(&bucket)?.as_mut_slice();
        slots
            .iter_mut()
            .find(|s| s.key == *key)
            .map(|s| &mut s.entry)
    }

    fn insert(&mut self, bucket: ContentBucket, key: CoverageKey, entry: Entry) {
        use std::collections::hash_map::Entry as MapEntry;
        match self.map.entry(bucket) {
            MapEntry::Vacant(slot) => {
                slot.insert(EntryBucket::One(EntrySlot { key, entry }));
                self.count += 1;
            }
            MapEntry::Occupied(mut slot) => {
                let bucket_val = slot.get_mut();
                if let Some(existing) = bucket_val.as_mut_slice().iter_mut().find(|s| s.key == key)
                {
                    existing.entry = entry;
                } else {
                    bucket_val.push(EntrySlot { key, entry });
                    self.count += 1;
                }
            }
        }
    }

    fn remove_in_bucket(&mut self, bucket: ContentBucket, key: &CoverageKey) -> Option<Entry> {
        let (removed, empty) = self.map.get_mut(&bucket)?.remove_key(key);
        if empty {
            self.map.remove(&bucket);
        }
        if removed.is_some() {
            self.count -= 1;
        }
        removed
    }

    fn retain(&mut self, mut pred: impl FnMut(&Entry) -> bool) -> usize {
        let mut removed = 0usize;
        self.map.retain(|_, bucket| match bucket {
            EntryBucket::One(slot) => {
                if pred(&slot.entry) {
                    true
                } else {
                    removed += 1;
                    false
                }
            }
            EntryBucket::Many(slots) => {
                let before = slots.len();
                slots.retain(|slot| pred(&slot.entry));
                removed += before - slots.len();
                if slots.len() == 1 {
                    let only = slots.pop().expect("len == 1");
                    *bucket = EntryBucket::One(only);
                    true
                } else {
                    !slots.is_empty()
                }
            }
        });
        self.count -= removed;
        removed
    }

    fn iter(&self) -> impl Iterator<Item = (ContentBucket, CoverageKey, &Entry)> {
        self.map
            .iter()
            .flat_map(|(&bucket, b)| b.as_slice().iter().map(move |s| (bucket, s.key, &s.entry)))
    }

    fn values(&self) -> impl Iterator<Item = &Entry> {
        self.map
            .values()
            .flat_map(|b| b.as_slice().iter().map(|s| &s.entry))
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.map
            .values_mut()
            .flat_map(|b| b.as_mut_slice().iter_mut().map(|s| &mut s.entry))
    }

    #[cfg(test)]
    fn contains_key(&self, key: &CoverageKey) -> bool {
        self.iter().any(|(_, k, _)| k == *key)
    }

    #[cfg(test)]
    fn get_by_key_mut(&mut self, key: &CoverageKey) -> Option<&mut Entry> {
        self.map
            .values_mut()
            .flat_map(|b| b.as_mut_slice().iter_mut())
            .find(|s| s.key == *key)
            .map(|s| &mut s.entry)
    }
}

#[cfg(test)]
impl std::ops::Index<&CoverageKey> for EntryTable {
    type Output = Entry;

    fn index(&self, key: &CoverageKey) -> &Self::Output {
        self.iter()
            .find(|(_, k, _)| k == key)
            .map(|(_, _, e)| e)
            .expect("entry key present")
    }
}

/// A retained coverage entry: one arena block per placement key.
#[derive(Clone, Copy)]
struct Entry {
    /// First word of the block — the count word's address.
    base: u32,
    /// First texel word of the block, arena-absolute.
    texel_base: u32,
    /// Whole block words — the accounting unit.
    words: u32,
    /// Geometry slots the block reserves.
    geometry_slots: u32,
    /// This commit's first `paths` record while the entry awaits
    /// generation — the compaction's record fix-up needs it.
    record: u32,
    /// The consecutive records generating the entry, one per row slice.
    slices: u32,
    /// The generating frame's submit landed. Entries that never made
    /// it into a submission die at the next `begin_frame`, so no frame
    /// can replay a block whose kernels never ran.
    generated: bool,
    /// At least one ordinary draw needs this coverage beyond picture generation.
    retained: bool,
    /// While a compaction's copies are unrecorded, the block base in
    /// `compaction`'s source buffer where this entry's valid content
    /// lives.
    src: Option<u32>,
    /// Commit epoch of last use — the undrawn-eviction order.
    last_used: u64,
    /// Whether the generating placement was clipped to the surface.
    clipped: bool,
    /// Biased generation-frame grid origin `(bound.rect.xy - 2.0)` that packed
    /// 3-word geometry records are encoded relative to.
    origin: [f32; 2],
    /// Full device-space raster transform the block was generated under.
    full_raster: Affine,
    /// Full device-space visible rect `[x0, y0, x1, y1]` under `full_raster`.
    full_rect: [f32; 4],
    /// Integer generation offset subtracted from unclipped arena geometry.
    gen_offset: [i32; 2],
}

/// Consecutive zero-miss frames before releasing large generation scratch buffers on Metal.
#[cfg(target_vendor = "apple")]
const IDLE_HIT_FRAMES: u32 = 4;
/// Minimum resident scratch size (bytes) eligible for early hit-streak release on Metal.
#[cfg(target_vendor = "apple")]
const IDLE_SCRATCH_THRESHOLD: u64 = 512 << 10;
/// Minimum saved bytes required to trigger async single-entry arena compaction on Metal.
#[cfg(target_vendor = "apple")]
const ASYNC_SHRINK_MIN_SAVED_BYTES: u64 = 512 << 10;

/// A compaction's pending copies: the buffer live content sits in and
/// each generated entry's `(src, dst, len)` byte range into the fresh
/// arena (water-rs/waterui#3081 §3.3).
struct Compaction {
    source: wgpu::Buffer,
    #[cfg(target_vendor = "apple")]
    source_mtl: Option<RawMtlBuffer>,
    copies: Vec<(u64, u64, u64)>,
    /// When planned by async single-entry arena shrink, remembers
    /// `(key, old_texel_base_word, new_geom_words, texel_words)` so a
    /// same-frame `compact()` preserves the two non-contiguous source ranges.
    #[cfg(target_vendor = "apple")]
    split_shrink: Option<(CoverageKey, u32, u32, u32)>,
}

#[cfg(target_vendor = "apple")]
struct PendingArenaShrink {
    key: CoverageKey,
    bucket: ContentBucket,
    arena_gen: u64,
    header_buf: RawMtlBuffer,
    ready: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

/// The retained coverage arena: one storage buffer whose per-entry
/// blocks carry a count header, the emitted geometry records and the
/// packed R8 texels. Blocks are appended through a bump frontier;
/// holes from evicted or rolled-back entries are reclaimed by
/// compaction under the 2× rule (§3.3) — in place while the buffer
/// holds the live set and its headroom, into a larger buffer only when
/// it does not (water-rs/waterui#4108).
#[cfg(target_vendor = "apple")]
type MtlBufferRef<'a> = &'a objc2::runtime::ProtocolObject<dyn objc2_metal::MTLBuffer>;

#[cfg(target_vendor = "apple")]
#[derive(Clone)]
struct RawMtlBuffer(
    objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLBuffer>>,
);

#[cfg(target_vendor = "apple")]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "owned exclusively by GpuCoverage on GpuRenderer's render thread"
)]
// SAFETY: owned exclusively by `GpuCoverage` on `GpuRenderer`'s render thread.
unsafe impl Send for RawMtlBuffer {}

#[cfg(target_vendor = "apple")]
// SAFETY: owned exclusively by `GpuCoverage` on `GpuRenderer`'s render thread.
unsafe impl Sync for RawMtlBuffer {}

#[cfg(target_vendor = "apple")]
fn create_metal_private_buffer(
    device: &wgpu::Device,
    label: &'static str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> (wgpu::Buffer, Option<RawMtlBuffer>) {
    use objc2_metal::{MTLDevice as _, MTLResourceOptions};
    let len = usize::try_from(size.max(16)).unwrap_or(usize::MAX);
    // SAFETY: `device` is a live wgpu device; `as_hal` returns `None` if not Metal.
    let mtl = unsafe {
        device.as_hal::<wgpu::hal::metal::Api>().and_then(|hal| {
            hal.raw_device()
                .newBufferWithLength_options(len, MTLResourceOptions::StorageModePrivate)
        })
    };
    if let Some(mtl) = mtl {
        // SAFETY: `mtl` was allocated on this Metal device with `size` bytes.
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
        return (buffer, Some(RawMtlBuffer(mtl)));
    }
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    });
    (buffer, None)
}

struct CoverageArena {
    buffer: Option<wgpu::Buffer>,
    /// Native Metal handle for direct fast-path encoding on Apple targets.
    #[cfg(target_vendor = "apple")]
    mtl: Option<RawMtlBuffer>,
    /// Words `buffer` holds.
    words: u32,
    /// Bump frontier, always 8-word aligned.
    tail: u32,
    /// Layout changed; allocate its final capacity at `ensure`.
    pending: bool,
    /// Bumped on every buffer replacement; `bind0` is stale whenever it
    /// differs from the generation `bind0` was built against.
    generation: u64,
    /// The staging buffer in-place compactions move blocks through,
    /// created by the first one.
    bounce: Option<wgpu::Buffer>,
    #[cfg(target_vendor = "apple")]
    bounce_mtl: Option<RawMtlBuffer>,
}

impl CoverageArena {
    const fn new() -> Self {
        Self {
            buffer: None,
            #[cfg(target_vendor = "apple")]
            mtl: None,
            words: 0,
            tail: 0,
            pending: false,
            generation: 0,
            bounce: None,
            #[cfg(target_vendor = "apple")]
            bounce_mtl: None,
        }
    }

    /// The arena's buffer, once the first frame with GPU draws sized it.
    const fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.buffer.as_ref()
    }

    /// Words the frame's allocations ask for — the buffer requirement.
    const fn required_words(&self) -> u32 {
        self.tail
    }

    fn trim(&mut self) {
        self.buffer = None;
        #[cfg(target_vendor = "apple")]
        {
            self.mtl = None;
            self.bounce_mtl = None;
        }
        self.bounce = None;
        self.words = 0;
        self.tail = 0;
        self.pending = false;
        self.generation += 1;
    }
}

/// Pipelines for the sparse boundary coverage stages.
struct Pipes {
    prepare_tiles: wgpu::ComputePipeline,
    prepare_complex: wgpu::ComputePipeline,
    prefix_strips: wgpu::ComputePipeline,
    tile_solve_and_emit: wgpu::ComputePipeline,
    integrate_complex_edges: wgpu::ComputePipeline,
    finalize_complex_pixels: wgpu::ComputePipeline,
    finalize_headers: wgpu::ComputePipeline,
    flatten: Option<wgpu::ComputePipeline>,
    emit_fragments_direct: Option<wgpu::ComputePipeline>,
    bins: Option<BinPipes>,
    strokes: Option<StrokePipes>,
    dashes: Option<DashPipes>,
}

struct BinPipes {
    prepare_dispatch: wgpu::ComputePipeline,
    bin: wgpu::ComputePipeline,
    fragment_bins: wgpu::ComputePipeline,
}

struct StrokePipes {
    stroke_emit: wgpu::ComputePipeline,
}

struct DashPipes {
    dash_length: wgpu::ComputePipeline,
    dash_scan_reduce: wgpu::ComputePipeline,
    dash_scan_blocks: wgpu::ComputePipeline,
    dash_scan_apply: wgpu::ComputePipeline,
    dash_fragments: wgpu::ComputePipeline,
    dash_args: wgpu::ComputePipeline,
    dash_emit: wgpu::ComputePipeline,
    bin_dashes: wgpu::ComputePipeline,
}

#[cfg(target_vendor = "apple")]
struct MetalBuffers {
    params: RawMtlBuffer,
    elements: RawMtlBuffer,
    paths: RawMtlBuffer,
    segments: RawMtlBuffer,
    coverage: Option<RawMtlBuffer>,
    strokes: RawMtlBuffer,
    args: RawMtlBuffer,
    work: Option<RawMtlBuffer>,
}

/// The frame's coverage scratch buffers, sized exactly by the R2 bound.
struct Buffers {
    params: wgpu::Buffer,
    elements: wgpu::Buffer,
    paths: wgpu::Buffer,
    segments: wgpu::Buffer,
    coverage: Option<wgpu::Buffer>,
    /// The stroke records, then the dash tables.
    strokes: wgpu::Buffer,
    args: wgpu::Buffer,
    work: Option<wgpu::Buffer>,
    #[cfg(target_vendor = "apple")]
    mtl: Option<MetalBuffers>,
}

/// The retained coverage arena and one commit's dispatch context.
/// Entries keyed by `path::placement` survive across frames — a draw
/// that finds its key replays the block with a per-draw shift, a miss
/// runs the kernels for it alone (water-rs/waterui#3081).
pub struct GpuCoverage {
    cache: super::PipelineCache,
    /// `GpuPath` record words for the frame's misses, in apply order.
    paths: Vec<[u32; PATH_WORDS]>,
    batch: Batch,
    batches: Vec<Batch>,
    uploads: Vec<wgpu::Buffer>,
    /// Retained coverage entries indexed by `(content, rule, surface)`
    /// (water-rs/waterui#3081).
    entries: EntryTable,
    /// True while `entries` may hold an entry whose `generated` flag has not
    /// been flipped by `submitted()` yet; avoids scanning `entries` on steady
    /// `begin_frame()` calls.
    has_ungenerated: bool,
    /// Key that missed in `touch_draw` during this commit, letting `draw()`
    /// skip a redundant lookup when no new entry was generated in between.
    last_touch_miss: Option<CoverageKey>,
    /// Commit ordinal — `Entry::last_used`'s clock.
    epoch: u64,
    /// Coverage generations this commit — `stats.paths_rasterized`.
    generated: u32,
    /// Block words summed over live entries — the compaction numerator.
    live_words: u64,
    /// Bytes held by entries no draw touched this commit.
    undrawn_bytes: u64,
    /// The undrawn byte budget — the engine's GPU-budget share.
    budget: u64,
    /// The device's binding limit.
    limit: CoverageLimit,
    /// The largest buffer the backend's allocator suballocates
    /// ([`crate::interop::suballocation_limit`]), `None` where it takes
    /// no hint. Bounds the ordered upload's staging chunks
    /// ([`Self::staging_chunk`]).
    suballocation: Option<u64>,
    /// An unrecorded compaction's copy plan. Held until a submit lands
    /// it — a failed or retried commit re-records it rather than
    /// pointing entries at content that never moved.
    compaction: Option<Compaction>,
    /// Compute input elements, all paths concatenated.
    elements: Vec<GpuElement>,
    element_sources: Vec<Arc<[GpuElement]>>,
    /// Compute stroker input: the stroke records of all paths concatenated,
    /// undashed paths first (dashed records form one contiguous range).
    strokes: Vec<GpuStrokeRecord>,
    /// Each path's stroke records, in apply order (empty for a fill).
    stroke_sources: Vec<Arc<[GpuStrokeRecord]>>,
    /// Each path's dash table, in apply order.
    dash_sources: Vec<Option<Arc<DashTable>>>,
    /// Each record's range of `input_runs`: the runs of its source's
    /// elements, or of its stroke records, that it reads
    /// (water-rs/waterui#4131).
    record_runs: Vec<Range<usize>>,
    /// The records' input runs, `[first, end)` into their sources.
    input_runs: Vec<[u32; 2]>,
    /// The dash tables' words behind the stroke records.
    dashes: Vec<u32>,
    /// One GPU draw per applied `GpuPath`, in apply order.
    draws: Vec<Draw>,
    /// CPU words of the frame's `draws` buffer: `ARGS_WORDS` per draw,
    /// the three count words supplied by the prologue's copies.
    draw_args: Vec<u32>,
    /// The per-draw indirect records: `INDIRECT | COPY_DST`.
    draws_buffer: Option<wgpu::Buffer>,
    /// Native Metal handle for `draws_buffer` on Apple targets.
    #[cfg(target_vendor = "apple")]
    draws_mtl: Option<RawMtlBuffer>,
    /// Snapshot of `(arena_gen, draw_args, entry_bases)` last written into
    /// `draws_buffer`; steady hit frames whose draws match skip prologue upload
    /// and count-word copies completely.
    draws_synced: Option<(u64, Vec<u32>, Vec<u32>)>,
    /// Per-batch scratch cap used to slice large high-resolution misses.
    scratch_limit: u64,
    /// The coverage arena: geometry records and texels, one block per entry.
    arena: CoverageArena,
    /// The prologue went into some surface's encoder already.
    encoded: bool,
    // Device objects, created on the first dispatch that needs them.
    layout: Option<wgpu::BindGroupLayout>,
    args_layout: Option<wgpu::BindGroupLayout>,
    pipes: Option<Pipes>,
    buffers: Option<Buffers>,
    /// Bumped whenever any buffer in `buffers` is allocated or released.
    buffers_gen: u64,
    /// Cached `(buffers_gen, arena_gen, bind, args_bind)` reused across frames.
    cached_binds: Option<(u64, u64, wgpu::BindGroup, wgpu::BindGroup)>,
    /// Leading bytes of `buffers.work` left dirty by the previous batch's header,
    /// `row_winding`, and `tile_nonempty` (`tile_delta` and `col_head` self-clean).
    work_dirty_prefix_bytes: u64,
    /// The last generating frame's working set as a fresh allocation would
    /// size it, reserved before optional picture admission while released
    /// ([`Self::generation_reservation`]).
    generation_bytes: u64,
    /// The time of the commit in progress, [`GpuCoverage::begin_frame`]'s.
    frame_time: Option<Instant>,
    /// The time of the last commit that needed the generation scratch; the
    /// idle interval is measured from it ([`GpuCoverage::idle_deadline`]).
    scratch_used: Option<Instant>,
    /// Consecutive submitted frames with GPU draws and zero misses; used to
    /// release large idle generation scratch promptly between rare misses on Metal.
    #[cfg(target_vendor = "apple")]
    hit_streak: u32,
    /// Pending async header readback for right-sizing a single-entry Metal arena.
    #[cfg(target_vendor = "apple")]
    pending_shrink: Option<PendingArenaShrink>,
    /// Reusable 16-byte shared Metal buffer for async arena header readback.
    #[cfg(target_vendor = "apple")]
    header_rb_pool: Option<RawMtlBuffer>,
    /// Signaled by the last miss command buffer's completion handler on Metal so
    /// retired scratch buffers are released only after GPU completion.
    #[cfg(target_vendor = "apple")]
    last_miss_done: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    /// Test-only snapshot of the compute stroker's scratch before later stages
    /// alias the front of `buffers.coverage`.
    #[cfg(test)]
    stroke_snapshot: Option<(wgpu::Buffer, u64)>,
}

/// Inline storage for a slice's input index runs so unsliced misses avoid
/// allocating a transient 1-element `Vec` on every commit.
enum SliceRuns {
    Empty,
    One([u32; 2]),
    Many(Vec<[u32; 2]>),
}

impl SliceRuns {
    const fn as_slice(&self) -> &[[u32; 2]] {
        match self {
            Self::Empty => &[],
            Self::One(run) => std::slice::from_ref(run),
            Self::Many(runs) => runs.as_slice(),
        }
    }

    fn push_coalesced(&mut self, next: [u32; 2]) {
        match self {
            Self::Empty => *self = Self::One(next),
            Self::One(run) => {
                if run[1] == next[0] {
                    run[1] = next[1];
                } else {
                    *self = Self::Many(vec![*run, next]);
                }
            }
            Self::Many(runs) => match runs.last_mut() {
                Some(run) if run[1] == next[0] => run[1] = next[1],
                _ => runs.push(next),
            },
        }
    }
}

/// One generation record of a miss: the bound of the rows it generates,
/// the generation-frame clip narrowed to them, and the inputs that reach
/// them ([`GpuCoverage::slices`]). `bound.segments` is the inputs'.
struct Slice {
    bound: GpuBound,
    clip: [f32; 4],
    inputs: InputCounts,
    /// Runs `[first, end)` of the path's elements, or of its stroke
    /// records, each a whole number of [`InputUnit`]s.
    runs: SliceRuns,
    /// Precomputed `(rows, totals)` against an empty batch, reused by `place`
    /// whenever the slice starts a fresh batch.
    solo: (BufferBounds, FrameTotals),
}

impl Slice {
    /// The whole of `path` at `bound`, clipped to `clip`.
    fn whole(
        path: &GpuPath,
        bound: GpuBound,
        clip: [f32; 4],
        solo: (BufferBounds, FrameTotals),
    ) -> Self {
        let inputs = path.inputs();
        let count = u32::try_from(inputs.elements.max(inputs.records)).expect("inputs fit u32");
        Self {
            bound,
            clip,
            inputs,
            runs: if count > 0 {
                SliceRuns::One([0, count])
            } else {
                SliceRuns::Empty
            },
            solo,
        }
    }
}

/// A contiguous range of misses sharing one temporary buffer allocation.
#[derive(Clone, Copy, Default)]
struct Batch {
    start: usize,
    end: usize,
    element_total: u32,
    stroke_total: u32,
    dash_total: u32,
    stage_total: u32,
    list_total: u32,
    dash_table_words: u32,
    seg_total: u32,
    bin_total: u32,
    totals: FrameTotals,
    row_total: u32,
    bound: BufferBounds,
}

/// The R2 bound of a batch's draws, split by the buffer each term sizes.
/// `record_prologue` and the output checks compare each bound buffer, not
/// the sum, with the device binding limit; the sum is decision R2's cap.
#[derive(Clone, Copy, Default)]
struct BufferBounds {
    elements: u64,
    paths: u64,
    segments: u64,
    /// The coverage scratch: bins, fragments, sort, groups, tokens, tiles.
    scratch: u64,
    /// The work-item buffer: row windings and strip/tile items.
    work: u64,
    /// The coverage arena blocks the frame allocates.
    arena: u64,
    /// The stroke records and dash cumulative lengths.
    strokes: u64,
    /// Records outside any binding-limited buffer.
    unbound: u64,
}

impl BufferBounds {
    const fn add(&mut self, other: &Self) {
        self.elements += other.elements;
        self.paths += other.paths;
        self.segments += other.segments;
        self.scratch += other.scratch;
        self.work += other.work;
        self.arena += other.arena;
        self.strokes += other.strokes;
        self.unbound += other.unbound;
    }

    const fn total(&self) -> u64 {
        self.elements
            + self.paths
            + self.segments
            + self.scratch
            + self.work
            + self.arena
            + self.strokes
            + self.unbound
    }

    /// The largest generation scratch buffer. The arena is retained
    /// output, not scratch, and is bound separately.
    fn largest_scratch(&self) -> u64 {
        [
            self.elements,
            self.paths,
            self.segments,
            self.scratch,
            self.work,
            self.strokes,
        ]
        .into_iter()
        .max()
        .expect("six buffers")
    }

    /// The largest bound buffer, the retained arena included.
    fn largest(&self) -> u64 {
        self.largest_scratch().max(self.arena)
    }

    /// Whether a batch of these rows can be dispatched: every buffer,
    /// the arena blocks included, within the binding limit and the whole
    /// within the per-batch cap.
    fn fits(&self, limit: CoverageLimit) -> bool {
        self.largest() <= limit.bytes && self.total() + FRAME_FIXED_BYTES <= GPU_COV_MAX_BYTES
    }
}

impl GpuCoverage {
    /// `suballocation` is the backend's
    /// [`crate::interop::suballocation_limit`].
    pub fn new(
        device: &wgpu::Device,
        suballocation: Option<u64>,
        budget: u64,
        cache: super::PipelineCache,
    ) -> Self {
        Self {
            cache,
            ..Self::with_limits(&device.limits(), suballocation, budget)
        }
    }

    /// The size bound of one ordered-upload staging chunk: the allocator's
    /// suballocation block where the backend has one, so a chunk
    /// suballocates from the blocks the allocator retains instead of
    /// taking a dedicated driver allocation every frame
    /// (water-rs/waterui#4174), and never above the binding limit.
    fn staging_chunk(&self) -> u64 {
        self.suballocation
            .map_or(self.limit.bytes, |block| block.min(self.limit.bytes))
    }

    fn with_limits(limits: &wgpu::Limits, suballocation: Option<u64>, budget: u64) -> Self {
        let limit = CoverageLimit::new(limits);
        let scratch_limit = if budget == u64::MAX {
            limit.bytes
        } else {
            SCRATCH_SLICE_LIMIT.min(limit.bytes)
        };
        Self {
            cache: super::PipelineCache::default(),
            paths: Vec::new(),
            batch: Batch::default(),
            batches: Vec::new(),
            uploads: Vec::new(),
            entries: EntryTable::new(),
            has_ungenerated: false,
            last_touch_miss: None,
            epoch: 0,
            generated: 0,
            live_words: 0,
            undrawn_bytes: 0,
            budget,
            limit,
            suballocation,
            compaction: None,
            elements: Vec::new(),
            element_sources: Vec::new(),
            strokes: Vec::new(),
            stroke_sources: Vec::new(),
            dash_sources: Vec::new(),
            record_runs: Vec::new(),
            input_runs: Vec::new(),
            dashes: Vec::new(),
            draws: Vec::new(),
            draw_args: Vec::new(),
            draws_buffer: None,
            #[cfg(target_vendor = "apple")]
            draws_mtl: None,
            draws_synced: None,
            scratch_limit,
            arena: CoverageArena::new(),
            encoded: false,
            layout: None,
            args_layout: None,
            pipes: None,
            buffers: None,
            buffers_gen: 0,
            cached_binds: None,
            work_dirty_prefix_bytes: 0,
            generation_bytes: 0,
            frame_time: None,
            scratch_used: None,
            #[cfg(target_vendor = "apple")]
            hit_streak: 0,
            #[cfg(target_vendor = "apple")]
            pending_shrink: None,
            #[cfg(target_vendor = "apple")]
            header_rb_pool: None,
            #[cfg(target_vendor = "apple")]
            last_miss_done: None,
            #[cfg(test)]
            stroke_snapshot: None,
        }
    }

    /// A frame's apply starts over: the pending records of a planned
    /// frame are committed from scratch (`pending.clear()` precedes
    /// the lowers that produce them, `mod.rs` commit flow). Entries the
    /// previous attempt allocated but never submitted die with it — a
    /// failed or retried commit can never leave a block whose kernels
    /// did not run for a later frame to replay (water-rs/waterui#3081).
    /// The holes they leave are the compaction rule's input.
    pub fn begin_frame(&mut self, now: Instant) {
        self.frame_time = Some(now);
        self.epoch += 1;
        self.paths.clear();
        self.batch = Batch::default();
        self.batches.clear();
        self.uploads.clear();
        self.elements.clear();
        self.element_sources.clear();
        self.strokes.clear();
        self.stroke_sources.clear();
        self.dash_sources.clear();
        self.record_runs.clear();
        self.input_runs.clear();
        self.dashes.clear();
        self.draws.clear();
        self.draw_args.clear();
        self.generated = 0;
        self.last_touch_miss = None;
        if self.has_ungenerated {
            if self.entries.retain(|e| e.generated) > 0 {
                self.draws_synced = None;
            }
            self.live_words = self.entries.values().map(|e| u64::from(e.words)).sum();
            self.has_ungenerated = false;
        }
        // Every surviving entry predates the bumped epoch: all undrawn.
        self.undrawn_bytes = self.live_words * 4;
        self.encoded = false;
    }

    fn draws_already_synced(&self) -> bool {
        let Some((arena_gen, args, bases)) = self.draws_synced.as_ref() else {
            return false;
        };
        self.draws_buffer.is_some()
            && *arena_gen == self.arena.generation
            && *args == self.draw_args
            && bases.len() == self.draws.len()
            && bases.iter().zip(&self.draws).all(|(&base, draw)| {
                self.entries
                    .get_in_bucket(draw.bucket, &draw.key)
                    .is_some_and(|e| e.base == base)
            })
    }

    /// Whether the frame carries GPU draws — the prologue and the
    /// arena sizing gate on it.
    pub const fn has_draws(&self) -> bool {
        !self.draws.is_empty()
    }

    /// Whether the frame's draws still need the coverage prologue
    /// recorded on the first encoded surface.
    pub fn needs_prologue(&self) -> bool {
        self.has_draws()
            && !self.encoded
            && (self.has_misses() || self.compaction.is_some() || !self.draws_already_synced())
    }

    /// GPU buffer bytes resident — the `Engine::memory()` contribution
    /// of scope item 8. While a compaction into a larger buffer is
    /// pending its source arena is still held next to the new one until
    /// the submit lands; an in-place one holds only the bounce buffer.
    pub fn bytes(&self) -> u64 {
        self.uploads.iter().map(wgpu::Buffer::size).sum::<u64>()
            + self.generation_resident_bytes()
            + self.arena.buffer.as_ref().map_or(0, wgpu::Buffer::size)
            + self.arena.bounce.as_ref().map_or(0, wgpu::Buffer::size)
            + self
                .compaction
                .as_ref()
                .filter(|compaction| self.arena.buffer.as_ref() != Some(&compaction.source))
                .map_or(0, |compaction| compaction.source.size())
            + self.draws_buffer.as_ref().map_or(0, wgpu::Buffer::size)
    }

    /// Resident storage plus the allocations the accepted frame will need.
    /// Admission uses the same layout as ensure, before creating buffers.
    pub fn planned_bytes(&self) -> u64 {
        let mut bytes = self.bytes();
        if !self.has_draws() {
            return bytes;
        }
        if self.arena.pending {
            bytes += u64::from(self.arena.words) * 4;
        }
        if let Some(copies) = self.in_place_copies() {
            bytes += bounce_size(copies)
                .saturating_sub(self.arena.bounce.as_ref().map_or(0, wgpu::Buffer::size));
        }
        let draws = (self.draws.len() as u64).max(1) * u64::from(ARGS_WORDS) * 4;
        bytes += draws.saturating_sub(self.draws_buffer.as_ref().map_or(0, wgpu::Buffer::size));
        if self.has_misses() {
            // `size_buffers` replaces a retained buffer by the one
            // `grown_size` names, so the frame adds the difference.
            let resident = self.generation_resident_bytes();
            bytes = bytes - resident + self.planned_generation_bytes();
        }
        bytes
    }

    /// The generation scratch `size_buffers` will hold for this frame's
    /// misses: each retained buffer grown by [`grown_size`], the fixed
    /// parameter and argument buffers at their sizes.
    fn planned_generation_bytes(&self) -> u64 {
        let resident = self.buffers.as_ref().map(|b| {
            [
                b.coverage.as_ref().map_or(0, wgpu::Buffer::size),
                b.elements.size(),
                b.strokes.size(),
                b.paths.size(),
                b.segments.size(),
                b.args.size(),
                b.work.as_ref().map_or(0, wgpu::Buffer::size),
            ]
        });
        scratch_bytes(
            allocation_sizes(self.generation_sizes()),
            resident,
            self.limit.bytes,
        )
    }

    fn generation_sizes(&self) -> [u64; 7] {
        let mut sizes = [0; 7];
        for &batch in self.batches.iter().chain(std::iter::once(&self.batch)) {
            for (peak, size) in sizes.iter_mut().zip(BatchPlan::sizes(batch)) {
                *peak = (*peak).max(size);
            }
        }
        sizes
    }

    fn generation_resident_bytes(&self) -> u64 {
        self.buffers.as_ref().map_or(0, |b| {
            b.params.size()
                + b.elements.size()
                + b.paths.size()
                + b.segments.size()
                + b.coverage.as_ref().map_or(0, wgpu::Buffer::size)
                + b.strokes.size()
                + b.args.size()
                + b.work.as_ref().map_or(0, wgpu::Buffer::size)
        })
    }

    /// The last generating frame's working set not resident now. Retained
    /// scratch is already in [`Self::bytes`], so this is zero until the idle
    /// interval releases it ([`Self::release_idle`]); released scratch will be needed again
    /// when picture misses rasterize, so optional image retention is not
    /// offered its working set.
    pub fn generation_reservation(&self) -> u64 {
        self.generation_bytes
            .saturating_sub(self.generation_resident_bytes())
    }

    /// Retained host input/draw-list allocation capacities.
    pub fn cpu_bytes(&self) -> u64 {
        (self.entries.capacity_bytes()
            + self.uploads.capacity() * std::mem::size_of::<wgpu::Buffer>()
            + self.batches.capacity() * std::mem::size_of::<Batch>()
            + self.paths.capacity() * std::mem::size_of::<[u32; PATH_WORDS]>()
            + self.elements.capacity() * std::mem::size_of::<GpuElement>()
            + self.element_sources.capacity() * std::mem::size_of::<Arc<[GpuElement]>>()
            + self.strokes.capacity() * std::mem::size_of::<GpuStrokeRecord>()
            + self.stroke_sources.capacity() * std::mem::size_of::<Arc<[GpuStrokeRecord]>>()
            + self.dash_sources.capacity() * std::mem::size_of::<Option<Arc<DashTable>>>()
            + self.record_runs.capacity() * std::mem::size_of::<Range<usize>>()
            + self.input_runs.capacity() * std::mem::size_of::<[u32; 2]>()
            + self.dashes.capacity() * std::mem::size_of::<u32>()
            + self.draws.capacity() * std::mem::size_of::<Draw>()
            + self.draw_args.capacity() * std::mem::size_of::<u32>()) as u64
    }

    /// The coverage arena's buffer, once `ensure` has sized it —
    /// `ENGINE_GROUP0` binding 4.
    pub const fn arena(&self) -> Option<&wgpu::Buffer> {
        self.arena.buffer()
    }

    /// Native Metal handles for `(arena, draws_buffer)` on Apple targets.
    #[cfg(target_vendor = "apple")]
    pub fn raw_mtl(&self) -> Option<(MtlBufferRef<'_>, MtlBufferRef<'_>)> {
        Some((
            self.arena.mtl.as_ref()?.0.as_ref(),
            self.draws_mtl.as_ref()?.0.as_ref(),
        ))
    }

    /// Bumped whenever the arena's buffer is replaced or dropped.
    pub const fn arena_generation(&self) -> u64 {
        self.arena.generation
    }

    /// The per-draw indirect-argument buffer — valid after `ensure`.
    pub const fn draws_buffer(&self) -> &wgpu::Buffer {
        self.draws_buffer.as_ref().expect("draws buffer")
    }

    /// Byte offset of `draw`'s three indirect argument records —
    /// `ARGS_OPAQUE`/`ARGS_PARTIAL`/`ARGS_NORMAL` further in.
    pub fn draw_base(draw: u32) -> u64 {
        u64::from(draw) * u64::from(ARGS_WORDS) * 4
    }

    /// Coverage generations this commit — the frame's
    /// `stats.paths_rasterized` contribution (water-rs/waterui#3081).
    pub const fn generated(&self) -> u32 {
        self.generated
    }

    /// Whether the frame's draws include misses — a compute pass and
    /// its timestamp pair exist only then.
    pub const fn has_misses(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Mark `key`'s entry live for this commit before any miss may
    /// evict it: the frame's drawn entries are never evicted (§3.3).
    #[cfg(test)]
    pub fn touch(&mut self, key: CoverageKey) {
        if let Some(entry) = self.entries.get_by_key_mut(&key)
            && entry.last_used != self.epoch
        {
            self.undrawn_bytes -= u64::from(entry.words) * 4;
            entry.last_used = self.epoch;
        }
    }

    /// Mark the resident entry matching `draw` (exact key or sub-pixel reuse
    /// within [`REUSE_TOL_PX`]) live for this commit before any miss may
    /// evict it.
    pub fn touch_draw(&mut self, draw: &GpuDraw) {
        let epoch = self.epoch;
        if let Some((_, _, entry)) = self.match_entry_mut(draw) {
            if entry.last_used != epoch {
                let words = u64::from(entry.words);
                entry.last_used = epoch;
                self.undrawn_bytes -= words * 4;
            }
        } else {
            self.last_touch_miss = Some(draw.key);
        }
    }

    /// Look up a resident entry matching `draw` in its single
    /// `(content, rule, surface)` bucket: exact key first, then any entry
    /// whose corners under `draw`'s transform land within [`REUSE_TOL_PX`] of
    /// an integer-shifted replay of the cached entry.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "integer shift is bounded by target coordinates and keeps exact/translation/affine reuse in one lookup"
    )]
    fn match_entry_mut(&mut self, draw: &GpuDraw) -> Option<(CoverageKey, [i32; 2], &mut Entry)> {
        let bucket = (draw.key.content(), draw.rule, draw.key.surface());
        let entry_bucket = self.entries.map.get_mut(&bucket)?;
        let slots = match entry_bucket {
            EntryBucket::One(slot) => {
                if slot.key == draw.key {
                    return Some((slot.key, draw.shift, &mut slot.entry));
                }
                std::slice::from_mut(slot)
            }
            EntryBucket::Many(slots) => {
                if let Some(pos) = slots.iter().position(|s| s.key == draw.key) {
                    let slot = &mut slots[pos];
                    return Some((slot.key, draw.shift, &mut slot.entry));
                }
                slots.as_mut_slice()
            }
        };
        let [xx, yx, xy, yy, ntx, nty] = draw.raster.as_coeffs();
        let draw_t = [
            ntx + f64::from(draw.shift[0]),
            nty + f64::from(draw.shift[1]),
        ];
        let new_clipped = draw.path.bound.clipped;
        let new_linear = draw.key.linear();
        for slot in slots {
            let cand_key = slot.key;
            let entry = &slot.entry;
            // A resident unclipped block holds the complete path, so it stays
            // valid even if a drifted conservative hull nudges past a viewport
            // edge (render pass scissor clips it). Only a clipped resident
            // block cannot serve an unclipped draw.
            if entry.clipped && !new_clipped {
                continue;
            }
            if cand_key.linear() == new_linear {
                let [_, _, _, _, otx, oty] = entry.full_raster.as_coeffs();
                let dx = draw_t[0] - otx;
                let dy = draw_t[1] - oty;
                if entry.clipped {
                    if dx.abs() <= REUSE_TOL_PX && dy.abs() <= REUSE_TOL_PX {
                        return Some((cand_key, [0, 0], &mut slot.entry));
                    }
                } else {
                    let rx = dx.round();
                    let ry = dy.round();
                    if (dx - rx).abs() <= REUSE_TOL_PX
                        && (dy - ry).abs() <= REUSE_TOL_PX
                        && rx.is_finite()
                        && ry.is_finite()
                        && rx.abs() < 1e9
                        && ry.abs() < 1e9
                        && let (Some(sx), Some(sy)) = (
                            entry.gen_offset[0].checked_add(rx as i32),
                            entry.gen_offset[1].checked_add(ry as i32),
                        )
                    {
                        return Some((cand_key, [sx, sy], &mut slot.entry));
                    }
                }
                continue;
            }
            if entry.full_raster.determinant().abs() <= 1e-12 {
                continue;
            }
            let new_raster = Affine::new([xx, yx, xy, yy, draw_t[0], draw_t[1]]);
            let delta = new_raster * entry.full_raster.inverse();
            let [a, b, c, d, tx, ty] = delta.as_coeffs();
            let [x0, y0, x1, y1] = entry.full_rect.map(f64::from);
            let (ds, draw_shift) = if entry.clipped {
                ([0_i32, 0_i32], [0_i32, 0_i32])
            } else {
                let cx = f64::midpoint(x0, x1);
                let cy = f64::midpoint(y0, y1);
                let ncx = a.mul_add(cx, c.mul_add(cy, tx));
                let ncy = b.mul_add(cx, d.mul_add(cy, ty));
                let delta_x = (ncx - cx).round();
                let delta_y = (ncy - cy).round();
                if !(delta_x.is_finite()
                    && delta_y.is_finite()
                    && delta_x.abs() < 1e9
                    && delta_y.abs() < 1e9)
                {
                    continue;
                }
                let ds = [delta_x as i32, delta_y as i32];
                let Some(sx) = entry.gen_offset[0].checked_add(ds[0]) else {
                    continue;
                };
                let Some(sy) = entry.gen_offset[1].checked_add(ds[1]) else {
                    continue;
                };
                (ds, [sx, sy])
            };
            let shift_x = f64::from(ds[0]);
            let shift_y = f64::from(ds[1]);
            let mut max_err = 0.0_f64;
            for &(x, y) in &[(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
                let nx = a.mul_add(x, c.mul_add(y, tx));
                let ny = b.mul_add(x, d.mul_add(y, ty));
                max_err = max_err
                    .max((nx - (x + shift_x)).abs())
                    .max((ny - (y + shift_y)).abs());
            }
            if max_err <= REUSE_TOL_PX {
                return Some((cand_key, draw_shift, &mut slot.entry));
            }
        }
        None
    }

    /// The frame's submit landed: entries it generated are replayable
    /// and a compaction's copies have executed (water-rs/waterui#3081).
    pub fn submitted(&mut self) {
        // The generation scratch outlives the frame that sized it, so the
        // next generating frame reuses it instead of allocating its own
        // (water-rs/waterui#4174): a buffer of a size no frame outgrows is
        // allocated once. After `IDLE_HIT_FRAMES` consecutive hit-only frames,
        // release large scratch (>= 512 KiB) so steady-state memory drops
        // promptly between infrequent sub-pixel misses while preserving
        // single-replay reuse and `idle_deadline`.
        #[cfg(target_vendor = "apple")]
        if self.has_misses() {
            self.hit_streak = 0;
        } else if self.has_draws() {
            self.hit_streak = self.hit_streak.saturating_add(1);
            if self.hit_streak >= IDLE_HIT_FRAMES
                && self.buffers.as_ref().is_some_and(|b| {
                    b.coverage.as_ref().map_or(0, wgpu::Buffer::size)
                        + b.work.as_ref().map_or(0, wgpu::Buffer::size)
                        >= IDLE_SCRATCH_THRESHOLD
                })
                && self
                    .last_miss_done
                    .as_ref()
                    .is_none_or(|f| f.load(std::sync::atomic::Ordering::Acquire) != 0)
            {
                if let Some(bufs) = self.buffers.as_mut() {
                    bufs.coverage = None;
                    bufs.work = None;
                    if let Some(m) = bufs.mtl.as_mut() {
                        m.coverage = None;
                        m.work = None;
                    }
                }
                self.buffers_gen += 1;
                self.cached_binds = None;
                self.work_dirty_prefix_bytes = 0;
                self.scratch_used = None;
            }
        }
        if !self.encoded {
            return;
        }
        for entry in self.entries.values_mut() {
            entry.generated = true;
            entry.src = None;
        }
        self.has_ungenerated = false;
        self.compaction = None;
        self.uploads.clear();
    }

    /// Whether large generation scratch buffers (`coverage` / `work`) are currently unallocated.
    #[cfg(target_vendor = "apple")]
    pub const fn scratch_idle_released(&self) -> bool {
        match self.buffers.as_ref() {
            None => true,
            Some(b) => b.coverage.is_none() && b.work.is_none(),
        }
    }

    /// Join one applied `GpuPath` draw into the frame, as the path's
    /// draw index. A resident entry replays its block untouched; a miss
    /// allocates a block, evicts undrawn entries LRU-first over the
    /// budget, and pushes the generation records the kernels run on —
    /// one, or one per row slice when the whole path's scratch does not
    /// fit a batch ([`GpuCoverage::slices`]). `retain` marks coverage an
    /// ordinary draw needs past picture generation
    /// ([`GpuCoverage::finish_pictures`]). Nothing is allocated here:
    /// `ensure` creates the planned arena once admission accepted it.
    pub fn draw(&mut self, draw: &GpuDraw, retain: bool) -> Result<u32, RenderError> {
        if self.last_touch_miss == Some(draw.key) {
            return self.draw_miss(draw, retain);
        }
        let epoch = self.epoch;
        let bucket = (draw.key.content(), draw.rule, draw.key.surface());
        if let Some((key, shift, entry)) = self.match_entry_mut(draw) {
            entry.retained |= retain;
            let words = if entry.last_used == epoch {
                0
            } else {
                entry.last_used = epoch;
                u64::from(entry.words)
            };
            self.undrawn_bytes -= words * 4;
            self.draws.push(Draw { bucket, key, shift });
            return Ok(u32::try_from(self.draws.len() - 1).expect("draw count fits u32"));
        }
        self.draw_miss(draw, retain)
    }

    #[inline(never)]
    fn draw_miss(&mut self, draw: &GpuDraw, retain: bool) -> Result<u32, RenderError> {
        let &GpuDraw {
            raster,
            clip,
            path: ref prepared,
            ..
        } = draw;
        let bound = prepared.bound;
        if let Ok((rows, totals)) =
            path_rows(prepared, &prepared.inputs(), &bound, FrameTotals::default())
            && rows.fits(self.limit)
        {
            if rows.largest_scratch() > self.scratch_limit
                && prepared.has_slicing_profile()
                && let Ok(slices) =
                    self.slices_with_scratch(prepared, raster, clip, self.scratch_limit)
            {
                let sum_segs: usize = slices.iter().map(|s| s.bound.segments).sum();
                if sum_segs * 2 <= bound.segments * 3 {
                    return self.generate(draw, &slices, retain);
                }
            }
            let whole = Slice::whole(prepared, bound, clip, (rows, totals));
            return self.generate(draw, std::slice::from_ref(&whole), retain);
        }
        let slices = self.slices_with_scratch(prepared, raster, clip, self.limit.bytes)?;
        self.generate(draw, &slices, retain)
    }

    /// Allocate `draw`'s entry, `retain`ed across settles when asked,
    /// and push the generation records of `slices`, which cover its rows
    /// top to bottom, as its draw index.
    fn generate(
        &mut self,
        draw: &GpuDraw,
        slices: &[Slice],
        retain: bool,
    ) -> Result<u32, RenderError> {
        let &GpuDraw {
            key,
            shift,
            rule,
            raster,
            path: ref prepared,
            ..
        } = draw;
        // One block holds every slice's output, each slice's capacity
        // after the previous one's. Because row slices partition the
        // path's strips disjointly, their combined output never exceeds
        // the whole path's bound.
        let geometry_slots: usize = slices
            .iter()
            .map(|slice| slice.bound.instance_cap)
            .sum::<usize>()
            .min(prepared.bound.instance_cap);
        let texels: usize = slices
            .iter()
            .map(|slice| slice.bound.texels.div_ceil(4))
            .sum::<usize>()
            .min(prepared.bound.texels.div_ceil(4));
        let geometry_slots = u32::try_from(geometry_slots).expect("instance cap fits u32");
        let texels = u32::try_from(texels).expect("texel words fit u32");
        let bucket = (key.content(), rule, key.surface());
        let block_words = (BLOCK_HEADER_WORDS + geometry_slots * GEOMETRY_WORDS + texels)
            .next_multiple_of(GEOMETRY_WORDS);
        let record = u32::try_from(self.paths.len()).expect("path count fits u32");
        // Bias the relative origin by -2 px so a 1-ULP f32 bbox undershoot
        // inside `grid_rect` never wraps the unsigned 16-bit relative offset.
        let origin = [prepared.bound.rect[0] - 2.0, prepared.bound.rect[1] - 2.0];
        let (full_raster, full_rect, gen_offset, clipped) = draw_device_frame(draw);
        let slice_count = u32::try_from(slices.len()).expect("slice count fits u32");
        let (base, texel_base) = if self.entries.len() == 1
            && block_words <= self.arena.words
            && let Some(EntryBucket::One(slot)) = self.entries.map.get_mut(&bucket)
            && slot.entry.last_used < self.epoch
        {
            // Single-entry steady-state replacement: reuse the bucket slot and
            // arena front in place with one hash lookup and zero allocations.
            let old_words = u64::from(slot.entry.words);
            let texel_base = BLOCK_HEADER_WORDS + geometry_slots * GEOMETRY_WORDS;
            slot.key = key;
            slot.entry = Entry {
                base: 0,
                texel_base,
                words: block_words,
                geometry_slots,
                record,
                slices: slice_count,
                generated: false,
                retained: retain,
                src: None,
                last_used: self.epoch,
                clipped,
                origin,
                full_raster,
                full_rect,
                gen_offset,
            };
            self.undrawn_bytes -= old_words * 4;
            self.live_words = u64::from(block_words);
            self.arena.tail = block_words;
            self.compaction = None;
            (0, texel_base)
        } else {
            self.evict_superseded(bucket);
            let (base, texel_base, block_words) = self.alloc_block(geometry_slots, texels)?;
            self.entries.insert(
                bucket,
                key,
                Entry {
                    base,
                    texel_base,
                    words: block_words,
                    geometry_slots,
                    record,
                    slices: slice_count,
                    generated: false,
                    retained: retain,
                    src: None,
                    last_used: self.epoch,
                    clipped,
                    origin,
                    full_raster,
                    full_rect,
                    gen_offset,
                },
            );
            (base, texel_base)
        };
        for (index, slice) in slices.iter().enumerate() {
            self.push_slice(
                prepared,
                slice,
                index > 0,
                (rule, raster),
                (base, texel_base),
                origin,
            );
        }
        self.has_ungenerated = true;
        self.last_touch_miss = None;
        self.generated += 1;
        self.draws.push(Draw { bucket, key, shift });
        Ok(u32::try_from(self.draws.len() - 1).expect("draw count fits u32"))
    }

    /// The row slices that generate `prepared`, placed at its bound in a
    /// generation frame whose raster is `raster` and clip `clip`: the
    /// whole path when its rows fit an empty batch
    /// ([`BufferBounds::fits`]), otherwise the fewest consecutive windows
    /// of whole strips, top to bottom, each the largest that fits on its
    /// own (water-rs/waterui#4108). The kernels compute winding along rows
    /// only, so a window is generated exactly by the path's record with
    /// its clip narrowed to the window's rows and its inputs narrowed to
    /// the [`InputUnit`]s reaching them (water-rs/waterui#4131): it
    /// flattens and strokes only those, and bins only the segments
    /// reaching its rows. Its grid is the bbox of those units' segments
    /// within the window, a part of the whole path's.
    ///
    /// A unit is read by every window its rows, widened by a row on each
    /// side for the kernels' f32 evaluation as the row profile's charges
    /// are, reach; the slices together read the path's inputs about once,
    /// a unit across a slice boundary once per slice it reaches. A path
    /// one of whose strips does not fit an empty batch, or whose slices'
    /// blocks together pass the binding limit, refuses the draw before
    /// anything is appended.
    #[cfg(test)]
    fn slices(
        &self,
        prepared: &GpuPath,
        raster: Affine,
        clip: [f32; 4],
    ) -> Result<Vec<Slice>, RenderError> {
        self.slices_with_scratch(prepared, raster, clip, self.limit.bytes)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::too_many_lines,
        reason = "the placed bound's rows are integers, and strip indices are clamped to them"
    )]
    fn slices_with_scratch(
        &self,
        prepared: &GpuPath,
        raster: Affine,
        clip: [f32; 4],
        scratch_cap: u64,
    ) -> Result<Vec<Slice>, RenderError> {
        let bound = prepared.bound;
        let scratch_cap = scratch_cap.min(self.limit.bytes);
        if let Ok((rows, totals)) =
            path_rows(prepared, &prepared.inputs(), &bound, FrameTotals::default())
            && rows.fits(self.limit)
            && rows.largest_scratch() <= scratch_cap
        {
            return Ok(vec![Slice::whole(prepared, bound, clip, (rows, totals))]);
        }
        let [.., ty] = raster.as_coeffs();
        let strip = i32::try_from(STRIP_H).expect("strip height fits i32");
        let [top, bottom] = [bound.rect[1], bound.rect[3]].map(|row| row as i32);
        let strips = usize::try_from(bottom - top)
            .expect("the bound's rows")
            .div_ceil(STRIP_H);
        // The units reaching the bound's rows, each with the strips
        // `[first, last]` it reaches.
        let strip_of = |row: f64| ((row - f64::from(top)) / STRIP_H as f64).floor();
        let units = move || {
            prepared
                .input_units(raster)
                .filter_map(move |unit: InputUnit| {
                    let (first, last) = (strip_of(unit.top - 1.0), strip_of(unit.bottom + 1.0));
                    (last >= 0.0 && first < strips as f64).then(|| {
                        (
                            first.max(0.0) as usize,
                            (last as usize).min(strips - 1),
                            unit,
                        )
                    })
                })
        };
        // `starts[s]` and `ends[s]` sum the units whose first and last
        // strips lie below `s`: the strips `[from, to)` read
        // `starts[to] - ends[from]`.
        let mut starts = vec![InputCounts::default(); strips + 1];
        let mut ends = starts.clone();
        for (first, last, unit) in units() {
            starts[first + 1].add(&unit.counts);
            ends[last + 1].add(&unit.counts);
        }
        for sums in [&mut starts, &mut ends] {
            for i in 1..sums.len() {
                let previous = sums[i - 1];
                sums[i].add(&previous);
            }
        }
        let window = |from: usize, to: usize| -> Result<Option<(Slice, u64)>, RenderError> {
            let inputs = starts[to].less(&ends[from]);
            let row = |index: usize| top + i32::try_from(index).expect("strips fit i32") * strip;
            let rows = row(from)..row(to).min(bottom);
            let mut slice = prepared.row_slice(&bound, ty, rows);
            slice.segments = inputs.segments;
            let (rows, totals) = path_rows(prepared, &inputs, &slice, FrameTotals::default())?;
            let [_, rows_top, _, rows_bottom] = slice.rect;
            Ok(
                (rows.fits(self.limit) && rows.largest_scratch() <= scratch_cap).then(|| {
                    let slice = Slice {
                        bound: slice,
                        clip: [
                            clip[0],
                            clip[1].max(rows_top),
                            clip[2],
                            clip[3].min(rows_bottom),
                        ],
                        inputs,
                        runs: SliceRuns::Empty,
                        solo: (rows, totals),
                    };
                    (slice, rows.arena)
                }),
            )
        };
        let mut slices = Vec::new();
        // The slice each strip falls in.
        let mut slice_of = vec![0; strips];
        let mut arena = 0;
        let mut from = 0;
        while from < strips {
            let mut to = from + 1;
            let Some(mut fitting) = window(from, to)? else {
                // A single strip's inputs and scratch already pass the
                // binding limit, so every window would too, and the whole
                // path passes it.
                return Err(RenderError::Unsupported(
                    "GPU coverage input exceeds device buffer limit",
                ));
            };
            while to < strips {
                let Some(larger) = window(from, to + 1)? else {
                    break;
                };
                (fitting, to) = (larger, to + 1);
            }
            arena += fitting.1;
            if arena.min(block_bytes(&bound)) > self.limit.bytes {
                return Err(RenderError::Unsupported(
                    "GPU coverage output exceeds device buffer limit",
                ));
            }
            slice_of[from..to].fill(slices.len());
            slices.push(fitting.0);
            from = to;
        }
        // Each unit, in input order, joins the runs of the slices it
        // reaches.
        for (first, last, unit) in units() {
            for slice in &mut slices[slice_of[first]..=slice_of[last]] {
                slice.runs.push_coalesced(unit.inputs);
            }
        }
        Ok(slices)
    }

    /// Make the current batch the one a slice reading `inputs` at `bound`
    /// joins — a fresh one when it `continues` a path or does not fit the
    /// current one — add its rows to the batch's bound, and return the
    /// batch's totals with it.
    fn place(&mut self, prepared: &GpuPath, slice: &Slice, continues: bool) -> FrameTotals {
        let empty = |paths: usize| Batch {
            start: paths,
            end: paths,
            ..Batch::default()
        };
        if continues {
            let next = empty(self.paths.len());
            self.batches.push(std::mem::replace(&mut self.batch, next));
        }
        let (next, totals) = if self.batch.start == self.batch.end {
            slice.solo
        } else {
            let append = u32::try_from(slice.bound.segments)
                .ok()
                .and_then(|s| self.batch.seg_total.checked_add(s))
                .filter(|&s| s < MAX_BATCH_SEGMENTS)
                .and_then(|_| {
                    path_rows(prepared, &slice.inputs, &slice.bound, self.batch.totals).ok()
                })
                .and_then(|(rows, totals)| {
                    let mut next = self.batch.bound;
                    next.add(&rows);
                    (next.fits(self.limit)
                        && (next.largest_scratch() <= self.scratch_limit
                            || slice.solo.0.largest_scratch() > self.scratch_limit))
                        .then_some((next, totals))
                });
            append.unwrap_or_else(|| {
                let fresh = empty(self.paths.len());
                self.batches.push(std::mem::replace(&mut self.batch, fresh));
                slice.solo
            })
        };
        self.batch.bound = next;
        totals
    }

    /// Append one slice's generation record to the frame's batches. A
    /// continuing slice — any after an entry's first — starts a batch of
    /// its own, since it reads the counters its predecessor's batch left
    /// in the block header; every other slice joins the current batch
    /// when it fits there. [`GpuCoverage::slices`] checked that each fits
    /// an empty batch.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "device coordinates are f32"
    )]
    fn push_slice(
        &mut self,
        prepared: &GpuPath,
        slice: &Slice,
        continues: bool,
        (rule, raster): (u32, Affine),
        (base, texel_base): (u32, u32),
        origin: [f32; 2],
    ) {
        let GpuPath {
            elements,
            strokes,
            stroke,
            dash,
            ..
        } = prepared;
        let Slice {
            ref bound,
            clip,
            ref inputs,
            ref runs,
            ..
        } = *slice;
        let totals = self.place(prepared, slice, continues);
        let elem_base = self.batch.element_total;
        let [xx, yx, xy, yy, tx, ty] = raster.as_coeffs();
        let mut words = [0u32; PATH_WORDS];
        // atom[0..3]: bbox ordered-bits +inf/-inf seeds (the kernel's
        // atomicMin/Max operates on the monotone float->ordered map);
        // atom[4..7]: counters at 0.
        words[0] = 0xff80_0000;
        words[1] = 0xff80_0000;
        words[2] = 0x007f_ffff;
        words[3] = 0x007f_ffff;
        words[8] = elem_base;
        words[9] = u32::try_from(inputs.elements).expect("elements fit u32");
        words[10] = self.batch.seg_total;
        words[11] = u32::try_from(bound.segments).expect("segments fit u32");
        words[13] = texel_base;
        words[14] = base + BLOCK_HEADER_WORDS;
        words[15] = rule;
        words[16] = u32::try_from(bound.grid_w).expect("grid fits u32");
        words[17] = u32::try_from(bound.grid_h).expect("grid fits u32");
        words[18] = self.batch.row_total;
        words[19] = self.batch.totals.strips;
        // affine = (a, c, b, d); translate = (e, f)
        words[20] = (xx as f32).to_bits();
        words[21] = (xy as f32).to_bits();
        words[22] = (yx as f32).to_bits();
        words[23] = (yy as f32).to_bits();
        words[24] = (tx as f32).to_bits();
        words[25] = (ty as f32).to_bits();
        words[26] = clip[2].to_bits();
        words[27] = clip[3].to_bits();
        words[28] = self.batch.totals.tiles;
        words[34] = clip[0].to_bits();
        words[35] = clip[1].to_bits();
        // The compute stroker's path parameters. `stroke_base` is written at
        // dispatch, where the record order is known; `dash_base = u32::MAX`
        // marks both fills and undashed strokes as undashed.
        words[40] = u32::MAX;
        if !strokes.is_empty() {
            words[37] = stroke.half_width.to_bits();
            words[38] = stroke.miter_limit.to_bits();
            words[39] = stroke.start_cap
                | stroke.end_cap << 2
                | u32::from(dash.as_deref().is_some_and(|dash| dash.merge_start)) << 4
                | stroke.k_cap << 8;
            words[44] = self.batch.stage_total;
        }
        if let Some(dash) = dash.as_deref() {
            words[40] = self.batch.dash_table_words;
            words[41] = u32::try_from(dash.cum.len() - 1).expect("dash entries fit u32");
            [words[42], words[43]] = dash.phase;
        }
        words[CONTINUES_WORD] = u32::from(continues);
        words[46] = origin[0].to_bits();
        words[47] = origin[1].to_bits();

        self.paths.push(words);
        self.batch.end = self.paths.len();
        self.batch.element_total += u32::try_from(inputs.elements).expect("elements fit u32");
        self.element_sources.push(Arc::clone(elements));
        let records = u32::try_from(inputs.records).expect("stroke records fit u32");
        // The R2 cap above bounds the records far below `u32::MAX`.
        self.batch.stroke_total += records;
        self.stroke_sources.push(Arc::clone(strokes));
        if let Some(dash) = dash {
            self.batch.dash_total += records;
            self.batch.stage_total += u32::try_from(inputs.stage).expect("staging fits u32");
            self.batch.list_total +=
                u32::try_from(inputs.dash_fragments()).expect("fragments fit u32");
            self.batch.dash_table_words +=
                u32::try_from(dash.cum.len() * 2).expect("dash table fits u32");
        }
        self.dash_sources.push(dash.clone());
        let first_run = self.input_runs.len();
        self.input_runs.extend_from_slice(runs.as_slice());
        self.record_runs.push(first_run..self.input_runs.len());
        self.batch.seg_total += u32::try_from(bound.segments).expect("segments");
        self.batch.bin_total += u32::try_from(bound.bins).expect("bins");
        self.batch.totals = totals;
        self.batch.row_total += u32::try_from(bound.grid_h).expect("rows");
    }

    /// Settle the retained set once per commit, after the frame's
    /// entries were touched and before any miss allocates (§3.3).
    /// Retained-but-undrawn entries pay for themselves: they are evicted
    /// LRU-first until they fit the budget again. Entries this frame
    /// drew — `last_used` at the current epoch — are never touched. When
    /// the frame draws coverage and the arena's frontier then exceeds
    /// twice the live words, the live blocks are repacked to the front,
    /// whether or not any draw misses. A frame without GPU
    /// draws records no encoder work to carry the copies, so its
    /// compaction waits for the next frame that has some.
    #[inline]
    pub fn settle(&mut self, draws_coverage: bool) {
        self.evict_undrawn();
        #[cfg(target_vendor = "apple")]
        self.try_async_arena_shrink(draws_coverage);
        if draws_coverage && u64::from(self.arena.tail) > 2 * self.live_words {
            self.compact(0)
                .expect("the live blocks fit the arena they came from");
        }
    }

    /// Non-blocking single-entry arena right-sizing on Apple Metal: once the
    /// miss command buffer's 12-byte header readback finishes, repack the single
    /// resident entry into an exact-fit arena when doing so reclaims at least
    /// `ASYNC_SHRINK_MIN_SAVED_BYTES` and 25% of the allocated buffer.
    #[cfg(target_vendor = "apple")]
    fn try_async_arena_shrink(&mut self, draws_coverage: bool) {
        use objc2_metal::MTLBuffer as _;
        use std::sync::atomic::Ordering;
        if !draws_coverage
            || self.compaction.is_some()
            || self.last_touch_miss.is_some()
            || self.arena.pending
            || self.entries.len() != 1
        {
            return;
        }
        let Some(ready) = self
            .pending_shrink
            .as_ref()
            .map(|p| p.ready.load(Ordering::Acquire) != 0)
        else {
            return;
        };
        if !ready {
            return;
        }
        let pending = self.pending_shrink.take().expect("checked above");
        // SAFETY: `pending.header_buf` is a 16-byte `StorageModeShared` buffer
        // whose 12-byte GPU copy completed before `ready` was released.
        let header: [u32; 3] = unsafe {
            let ptr = pending.header_buf.0.contents().as_ptr().cast::<u32>();
            [*ptr, *ptr.add(1), *ptr.add(2)]
        };
        self.header_rb_pool = Some(pending.header_buf);

        if pending.arena_gen != self.arena.generation {
            return;
        }
        let Some(entry) = self.entries.get_in_bucket(pending.bucket, &pending.key) else {
            return;
        };
        if !entry.generated || entry.base != 0 || entry.last_used != self.epoch {
            return;
        }
        let inst_count = header[0];
        let texel_words = header[2];
        if inst_count > entry.geometry_slots
            || entry.texel_base.saturating_add(texel_words) > entry.words
        {
            return;
        }
        let new_geom_words = BLOCK_HEADER_WORDS + inst_count * GEOMETRY_WORDS;
        let new_words = (new_geom_words + texel_words)
            .next_multiple_of(GEOMETRY_WORDS)
            .max(16);
        let cur_words = self.arena.words;
        if cur_words <= new_words
            || u64::from(cur_words - new_words) * 4 < ASYNC_SHRINK_MIN_SAVED_BYTES
            || u64::from(new_words) * 4 > u64::from(cur_words) * 3
        {
            return;
        }
        let Some(old_buf) = self.arena.buffer.clone() else {
            return;
        };
        let old_mtl = self.arena.mtl.clone();
        let old_texel_base = entry.texel_base;
        let mut copies = Vec::with_capacity(2);
        copies.push((0u64, 0u64, u64::from(new_geom_words) * 4));
        if texel_words > 0 {
            copies.push((
                u64::from(old_texel_base) * 4,
                u64::from(new_geom_words) * 4,
                u64::from(texel_words) * 4,
            ));
        }
        let entry_mut = self
            .entries
            .get_in_bucket_mut(pending.bucket, &pending.key)
            .expect("entry checked above");
        entry_mut.base = 0;
        entry_mut.texel_base = new_geom_words;
        entry_mut.geometry_slots = inst_count;
        entry_mut.words = new_words;
        entry_mut.src = Some(0);

        self.live_words = u64::from(new_words);
        self.arena.tail = new_words;
        self.arena.words = new_words;
        self.arena.pending = true;
        self.draws_synced = None;
        self.compaction = Some(Compaction {
            source: old_buf,
            source_mtl: old_mtl,
            copies,
            split_shrink: Some((pending.key, old_texel_base, new_geom_words, texel_words)),
        });
    }

    /// Drop undrawn placements in the same `(content, rule, surface)` bucket
    /// before allocating a new placement for it: a transforming or scaling path
    /// supersedes its prior-frame placement in O(1) without allocating or
    /// retaining dead copies until the undrawn budget fills. Entries drawn this
    /// frame (`last_used == epoch`) are untouched.
    fn evict_superseded(&mut self, bucket: ContentBucket) {
        let mut evicted = 0u64;
        let mut removed_count = 0usize;
        let remove_bucket = match self.entries.map.get_mut(&bucket) {
            None => return,
            Some(EntryBucket::One(slot)) => {
                if slot.entry.last_used < self.epoch {
                    evicted += u64::from(slot.entry.words);
                    removed_count += 1;
                    true
                } else {
                    false
                }
            }
            Some(EntryBucket::Many(slots)) => {
                let epoch = self.epoch;
                slots.retain(|slot| {
                    if slot.entry.last_used < epoch {
                        evicted += u64::from(slot.entry.words);
                        removed_count += 1;
                        false
                    } else {
                        true
                    }
                });
                if slots.len() == 1 {
                    let only = slots.pop().expect("len == 1");
                    self.entries.map.insert(bucket, EntryBucket::One(only));
                    false
                } else {
                    slots.is_empty()
                }
            }
        };
        if remove_bucket {
            self.entries.map.remove(&bucket);
        }
        self.entries.count -= removed_count;
        if evicted > 0 {
            self.undrawn_bytes -= evicted * 4;
            self.live_words -= evicted;
            if self.live_words == 0 {
                self.arena.tail = 0;
                self.compaction = None;
            }
        }
    }

    fn evict_undrawn(&mut self) {
        if self.undrawn_bytes <= self.budget {
            return;
        }
        let mut undrawn: Vec<(ContentBucket, CoverageKey, u64)> = self
            .entries
            .iter()
            .filter(|(_, _, e)| e.last_used < self.epoch)
            .map(|(bucket, key, e)| (bucket, key, e.last_used))
            .collect();
        undrawn.sort_by_key(|&(_, _, last_used)| last_used);
        for (bucket, key, _) in undrawn {
            if self.undrawn_bytes <= self.budget {
                break;
            }
            let entry = self
                .entries
                .remove_in_bucket(bucket, &key)
                .expect("undrawn entry");
            self.undrawn_bytes -= u64::from(entry.words) * 4;
            self.live_words -= u64::from(entry.words);
        }
    }

    /// Allocate a block of `geometry_slots` geometry records and
    /// `texels` texel words, compacting or growing the arena when the
    /// bump frontier cannot serve it.
    fn alloc_block(
        &mut self,
        geometry_slots: u32,
        texels: u32,
    ) -> Result<(u32, u32, u32), RenderError> {
        let block_words = (BLOCK_HEADER_WORDS + geometry_slots * GEOMETRY_WORDS + texels)
            .next_multiple_of(GEOMETRY_WORDS);
        // A block that does not fit at the tail repacks the live blocks
        // with room for it, growing the buffer only when they do not
        // fit it (§3.3).
        if u64::from(self.arena.tail) + u64::from(block_words) > u64::from(self.arena.words) {
            self.compact(block_words)?;
        }
        let base = self.arena.tail;
        self.arena.tail += block_words;
        self.live_words += u64::from(block_words);
        Ok((
            base,
            base + BLOCK_HEADER_WORDS + geometry_slots * GEOMETRY_WORDS,
            block_words,
        ))
    }

    /// Plan a repack of every live entry to the front of the arena,
    /// which must then hold the live words plus this frame's immediate
    /// need with a quarter of that as headroom (§3.3). The current
    /// buffer is reused whenever it holds that much; only a working set
    /// that outgrows it plans a replacement of exactly that size, so a
    /// scene whose live set churns at a steady size repacks in place and
    /// allocates nothing (water-rs/waterui#4108). A replacement is only
    /// planned: `ensure` creates it once, after layout planning and
    /// admission, however many repacks the commit ran. Generated entries
    #[cold]
    #[inline(never)]
    fn evict_undrawn_to_fit(&mut self, extra: u32) {
        let mut undrawn: Vec<(ContentBucket, CoverageKey, u64)> = self
            .entries
            .iter()
            .filter(|(_, _, e)| e.last_used < self.epoch)
            .map(|(bucket, key, e)| (bucket, key, e.last_used))
            .collect();
        undrawn.sort_by_key(|&(_, _, last_used)| last_used);
        for (bucket, key, _) in undrawn {
            if self.live_words + u64::from(extra) <= self.limit.words() {
                break;
            }
            let entry = self
                .entries
                .remove_in_bucket(bucket, &key)
                .expect("undrawn entry");
            self.undrawn_bytes -= u64::from(entry.words) * 4;
            self.live_words -= u64::from(entry.words);
        }
    }

    /// schedule one copy each into the coverage prologue; ungenerated
    /// ones redirect their dispatch record to the new block.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_lines,
        reason = "arena compaction handles live entry relocation, split shrink, and Metal buffer sync"
    )]
    fn compact(&mut self, extra: u32) -> Result<(), RenderError> {
        if self.live_words + u64::from(extra) > self.limit.words() {
            self.evict_undrawn_to_fit(extra);
        }
        let mut order: Vec<(ContentBucket, CoverageKey, u32, u32)> = self
            .entries
            .iter()
            .map(|(bucket, key, entry)| (bucket, key, entry.base, entry.words))
            .collect();
        order.sort_by_key(|&(_, _, base, _)| base);
        let mut tail = 0u32;
        let mut moves = Vec::with_capacity(order.len());
        for (bucket, key, _, words) in order {
            moves.push((bucket, key, tail));
            tail += words;
        }
        if u64::from(tail) + u64::from(extra) > self.limit.words() {
            return Err(RenderError::Unsupported(
                "GPU coverage output exceeds device buffer limit",
            ));
        }
        // The live set is bounded by the drawn set plus the undrawn
        // budget, so in steady state it churns rather than grows: the
        // headroom only absorbs the holes misses leave between repacks.
        // A quarter of the need amortizes each repack over `live / 4`
        // newly generated words, where doubling would hold the live set's
        // size again in empty capacity. Clamped to what one binding can
        // address; the live set plus the immediate need already fit.
        // A single-entry arena (`tail == 0`) needs only modest growth slack
        // (1/16) rather than 1/4 empty padding; multi-entry arenas keep 1/4
        // headroom to amortize repacks across live entries.
        let need = u64::from(tail) + u64::from(extra);
        let headroom = if tail == 0 { need / 16 } else { need / 4 };
        let words = (need + headroom).min(self.limit.words()).max(16);
        // Generated content's source: an unrecorded compaction's buffer
        // still holds it, otherwise the live arena does.
        let source = self
            .compaction
            .as_ref()
            .map(|compaction| compaction.source.clone())
            .or_else(|| self.arena.buffer.clone());
        #[cfg(target_vendor = "apple")]
        let source_mtl = self
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.source_mtl.clone())
            .or_else(|| self.arena.mtl.clone());
        #[cfg(target_vendor = "apple")]
        let prev_split_shrink = self
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.split_shrink);
        // `words` is the capacity the arena will have at `ensure`: the
        // resident buffer's, or an earlier repack's planned replacement,
        // and zero with neither. A planned replacement too small for this
        // repack is resized, never allocated twice.
        if u64::from(self.arena.words) < words {
            self.arena.words = u32::try_from(words).expect("arena words fit u32");
            self.arena.pending = true;
            #[cfg(target_vendor = "apple")]
            {
                self.pending_shrink = None;
            }
        }
        // Content repacked within the buffer it already lives in moves
        // only where its block shifts; a planned replacement receives
        // every generated block.
        let in_place = !self.arena.pending && source.as_ref() == self.arena.buffer.as_ref();
        let mut copies = Vec::new();
        for (bucket, key, new_base) in moves {
            let entry = self
                .entries
                .get_in_bucket_mut(bucket, &key)
                .expect("compaction entry");
            if entry.generated {
                let src = entry.src.unwrap_or(entry.base);
                #[cfg(target_vendor = "apple")]
                let handled_split = if let Some((split_key, old_tex, geom_w, tex_w)) =
                    prev_split_shrink
                    && split_key == key
                {
                    copies.push((
                        u64::from(src) * 4,
                        u64::from(new_base) * 4,
                        u64::from(geom_w) * 4,
                    ));
                    if tex_w > 0 {
                        copies.push((
                            u64::from(old_tex) * 4,
                            u64::from(new_base + geom_w) * 4,
                            u64::from(tex_w) * 4,
                        ));
                    }
                    true
                } else {
                    false
                };
                #[cfg(not(target_vendor = "apple"))]
                let handled_split = false;
                if !(handled_split || in_place && src == new_base) {
                    copies.push((
                        u64::from(src) * 4,
                        u64::from(new_base) * 4,
                        u64::from(entry.words) * 4,
                    ));
                }
                entry.src = Some(src);
            } else {
                let records = entry.record as usize..(entry.record + entry.slices) as usize;
                for record in &mut self.paths[records] {
                    record[14] = new_base + BLOCK_HEADER_WORDS;
                    record[13] =
                        new_base + BLOCK_HEADER_WORDS + entry.geometry_slots * GEOMETRY_WORDS;
                }
            }
            entry.texel_base =
                new_base + BLOCK_HEADER_WORDS + entry.geometry_slots * GEOMETRY_WORDS;
            entry.base = new_base;
        }
        self.compaction = source
            .filter(|_| !copies.is_empty())
            .map(|source| Compaction {
                source,
                #[cfg(target_vendor = "apple")]
                source_mtl,
                copies,
                #[cfg(target_vendor = "apple")]
                split_shrink: prev_split_shrink,
            });
        self.arena.tail = tail;
        Ok(())
    }

    /// Write `index`'s indirect records and stamp the anchor's per-draw
    /// slots once its global instance index is known: the draw's
    /// placement shift goes in `shape.half` and the block's texel base
    /// word in `uv.x`, which the cell-buffer vertex stage joins into
    /// every emitted instance. The count words arrive through the
    /// prologue's copies.
    #[expect(
        clippy::cast_precision_loss,
        reason = "the shift is a pixel-exact integer translation"
    )]
    pub fn write_draw(&mut self, index: u32, anchor_global: u32, anchor: &mut Instance) {
        let draw = self.draws[index as usize];
        let entry = self
            .entries
            .get_in_bucket(draw.bucket, &draw.key)
            .expect("drawn entry exists");
        anchor.shape.half = [
            draw.shift[0] as f32 + entry.origin[0],
            draw.shift[1] as f32 + entry.origin[1],
        ];
        anchor.uv[0] = f32::from_bits(entry.texel_base);
        anchor.uv[1] = 0.0;
        let first_vertex = (anchor_global + 1) * 8;
        let first_instance = entry.base / GEOMETRY_WORDS;
        let base = usize::try_from(index).expect("draw index") * ARGS_WORDS as usize;
        if self.draw_args.len() < base + ARGS_WORDS as usize {
            self.draw_args.resize(base + ARGS_WORDS as usize, 0);
        }
        self.draw_args[base..base + ARGS_WORDS as usize].copy_from_slice(&[
            // opaque: draw_indirect(4, n, first_vertex, first_instance) — GPU
            // coverage only emits 4-vertex quads (KIND_SPAN / KIND_REGION).
            4,
            0,
            first_vertex,
            first_instance,
            // partial: draw_indexed_indirect(6, n, 0, base_vertex, first_instance)
            6,
            0,
            0,
            first_vertex,
            first_instance,
            // normal: draw_indirect(6, n, first_vertex, first_instance)
            6,
            0,
            first_vertex,
            first_instance,
        ]);
    }

    /// Reject device limits before allocating the generated coverage.
    pub fn validate_output_sizes(&self, limits: &wgpu::Limits) -> Result<(), RenderError> {
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if u64::from(self.arena.required_words()) * 4 > limit {
            return Err(RenderError::Unsupported(
                "GPU coverage output exceeds device buffer limit",
            ));
        }
        Ok(())
    }

    /// Allocate the planned arena and size draw/compute buffers before optional
    /// images are admitted. Multiple commit-time repacks allocate only once.
    /// Its generation tells the renderer whether `bind0` is stale.
    pub fn ensure(&mut self, device: &wgpu::Device) -> Result<(), RenderError> {
        self.materialize_arena(device);
        let prev_draws = self.draws_buffer.as_ref().map(wgpu::Buffer::size);
        let needed_draws = (self.draws.len() as u64).max(1) * u64::from(ARGS_WORDS) * 4;
        if prev_draws.is_none_or(|sz| sz < needed_draws) {
            self.draws_synced = None;
            let usage = wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST
                | if cfg!(test) {
                    wgpu::BufferUsages::COPY_SRC
                } else {
                    wgpu::BufferUsages::empty()
                };
            #[cfg(target_vendor = "apple")]
            {
                let (buf, mtl) =
                    create_metal_private_buffer(device, "gpu draws", needed_draws, usage);
                self.draws_buffer = Some(buf);
                self.draws_mtl = mtl;
            }
            #[cfg(not(target_vendor = "apple"))]
            {
                self.draws_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gpu draws"),
                    size: needed_draws,
                    usage,
                    mapped_at_creation: false,
                }));
            }
        }
        if let Some(copies) = self.in_place_copies() {
            let size = bounce_size(copies);
            #[cfg(target_vendor = "apple")]
            {
                let (buf, mtl) = sized_metal_buffer(
                    device,
                    self.arena.bounce.as_ref(),
                    self.arena.bounce_mtl.as_ref(),
                    "coverage bounce",
                    size,
                    wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                );
                self.arena.bounce = Some(buf);
                self.arena.bounce_mtl = mtl;
            }
            #[cfg(not(target_vendor = "apple"))]
            {
                self.arena.bounce = Some(sized_buffer(
                    device,
                    self.arena.bounce.as_ref(),
                    "coverage bounce",
                    size,
                    wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
                ));
            }
        }
        if self.has_misses() {
            self.size_buffers(device, self.generation_sizes())?;
        }
        Ok(())
    }

    /// The pending compaction's copies when it repacks the arena within
    /// its resident buffer, which they reach through the bounce buffer.
    fn in_place_copies(&self) -> Option<&[(u64, u64, u64)]> {
        self.compaction
            .as_ref()
            .filter(|compaction| {
                !self.arena.pending && self.arena.buffer.as_ref() == Some(&compaction.source)
            })
            .map(|compaction| compaction.copies.as_slice())
    }

    fn materialize_arena(&mut self, device: &wgpu::Device) {
        if self.arena.pending {
            let size = u64::from(self.arena.words) * 4;
            let usage = wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST;
            #[cfg(target_vendor = "apple")]
            {
                let (buf, mtl) = create_metal_private_buffer(device, "coverage arena", size, usage);
                self.arena.buffer = Some(buf);
                self.arena.mtl = mtl;
            }
            #[cfg(not(target_vendor = "apple"))]
            {
                self.arena.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("coverage arena"),
                    size,
                    usage,
                    mapped_at_creation: false,
                }));
            }
            self.arena.pending = false;
            self.arena.generation += 1;
        }
    }

    /// All surfaces have encoded their draws. Picture-only coverage can leave
    /// now: submitted commands own the old arena until its readers complete.
    pub fn finish_pictures(&mut self) {
        if self.entries.retain(|entry| entry.retained) == 0 {
            return;
        }
        self.live_words = self
            .entries
            .values()
            .map(|entry| u64::from(entry.words))
            .sum();
        self.undrawn_bytes = self
            .entries
            .values()
            .filter(|entry| entry.last_used < self.epoch)
            .map(|entry| u64::from(entry.words) * 4)
            .sum();
        if self.entries.is_empty() {
            self.compaction = None;
            #[cfg(target_vendor = "apple")]
            {
                self.pending_shrink = None;
            }
            self.arena.trim();
        }
        // Mixed arenas reuse their existing storage. The next commit's
        // ordinary 2x compaction rule reclaims these holes without allocating
        // and copying a fresh arena after every picture generation frame.
    }

    /// When the generation scratch is due for release: the idle `interval`
    /// after the last commit that needed it, `None` while none is held (or
    /// when the interval never elapses).
    pub fn idle_deadline(&self, interval: Duration) -> Option<Instant> {
        self.buffers.as_ref()?;
        self.scratch_used?.checked_add(interval)
    }

    /// Releases the generation scratch when no commit has needed it for
    /// `interval` as of `now`, returning whether it did. The retained arena
    /// is output, not scratch, and stays.
    pub fn release_idle(&mut self, now: Instant, interval: Duration) -> bool {
        let due = self.idle_deadline(interval).is_some_and(|due| now >= due);
        if due {
            self.buffers = None;
            self.buffers_gen += 1;
            self.cached_binds = None;
            self.work_dirty_prefix_bytes = 0;
            self.scratch_used = None;
        }
        due
    }

    pub fn trim(&mut self) {
        self.generation_bytes = 0;
        self.entries.clear();
        self.has_ungenerated = false;
        self.last_touch_miss = None;
        self.compaction = None;
        self.live_words = 0;
        self.undrawn_bytes = 0;
        self.buffers = None;
        self.buffers_gen += 1;
        self.cached_binds = None;
        self.work_dirty_prefix_bytes = 0;
        self.scratch_used = None;
        #[cfg(target_vendor = "apple")]
        {
            self.hit_streak = 0;
            self.pending_shrink = None;
            self.header_rb_pool = None;
            self.last_miss_done = None;
        }
        self.uploads.clear();
        self.draws_buffer = None;
        #[cfg(target_vendor = "apple")]
        {
            self.draws_mtl = None;
        }
        self.draws_synced = None;
        self.arena.trim();
    }

    /// Direct Apple Metal coverage prologue: encodes compaction blits, batch
    /// staging copies, work clears, compute dispatches (with SIMD-parallel
    /// `prefix_strips_simd` and `tile_solve_and_emit_simd`), draw-arg copies,
    /// and optional async arena-header readback directly onto `encoder`'s
    /// underlying `MTLCommandBuffer` — avoiding `split_encoder` and per-miss
    /// wgpu compute recording. Returns `None` when the frame must fall back to
    /// [`Self::record_prologue`] (e.g. dashed strokes).
    #[cfg(target_vendor = "apple")]
    #[expect(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        reason = "prepares batch staging slices and dispatches the direct Metal prologue on 64-bit Apple targets"
    )]
    pub fn record_prologue_metal(
        &mut self,
        fast: &mut super::metal_fast::MetalFastPass,
        encoder: &mut wgpu::CommandEncoder,
        timestamps: bool,
    ) -> super::FastEncode {
        use super::metal_fast::{
            MetalCovBatch, MetalCovCompaction, MetalCovPrologue, MetalCovScratch,
        };
        use std::sync::Arc;
        use std::sync::atomic::AtomicU8;

        enum SliceSrc {
            Empty,
            Direct(usize),
            Packed(Range<usize>),
        }
        struct PrepBatch {
            params: [u32; PARAMS_WORDS],
            elem_src: SliceSrc,
            stroke_src: SliceSrc,
            path_range: Range<usize>,
            clear_work_bytes: usize,
            element_total: u32,
            stroke_total: u32,
            seg_total: u32,
            strip_total: u32,
            tile_total: u32,
            path_count: u32,
            uses_bins: bool,
            seeded_range: Range<usize>,
        }

        if self.encoded || !self.has_draws() {
            return super::FastEncode::Untimed;
        }
        if !self.has_misses() && self.compaction.is_none() && self.draws_already_synced() {
            self.encoded = true;
            return super::FastEncode::Untimed;
        }
        #[cfg(test)]
        if self.stroke_snapshot.is_some() {
            return super::FastEncode::Skipped;
        }
        if self.has_misses() {
            for b in self.batches.iter().chain(std::iter::once(&self.batch)) {
                if b.dash_total > 0 {
                    return super::FastEncode::Skipped;
                }
            }
        }
        let Some(arena_mtl) = self.arena.mtl.as_ref().map(|b| b.0.as_ref()) else {
            return super::FastEncode::Skipped;
        };
        let Some(draws_mtl) = self.draws_mtl.as_ref().map(|b| b.0.as_ref()) else {
            return super::FastEncode::Skipped;
        };

        let mut prep_batches = Vec::new();
        let mut seeded_all: Vec<(u64, u64)> = Vec::new();
        let mut dirty_prefix = self.work_dirty_prefix_bytes;

        if self.has_misses() {
            let Some(work_size) = self
                .buffers
                .as_ref()
                .and_then(|b| b.work.as_ref())
                .map(wgpu::Buffer::size)
            else {
                return super::FastEncode::Skipped;
            };
            self.elements.clear();
            self.strokes.clear();
            let batch_count = self.batches.len() + 1;
            prep_batches.reserve(batch_count);
            for index in 0..batch_count {
                let batch = self.batches.get(index).copied().unwrap_or(self.batch);
                let plan = BatchPlan::new(batch);
                let BatchPlan {
                    params,
                    work_clear_bytes,
                    uses_bins,
                    ..
                } = plan;
                let clear_bytes = work_clear_bytes.max(dirty_prefix).min(work_size);
                dirty_prefix = work_clear_bytes;

                let elem_src = if batch.element_total > 0 {
                    let direct_fill = batch.end - batch.start == 1
                        && self.record_runs[batch.start].len() == 1
                        && self.input_runs[self.record_runs[batch.start].start]
                            == [
                                0,
                                u32::try_from(self.element_sources[batch.start].len())
                                    .expect("elements fit u32"),
                            ];
                    if direct_fill {
                        SliceSrc::Direct(batch.start)
                    } else {
                        let start = self.elements.len();
                        for (rel, runs) in
                            self.record_runs[batch.start..batch.end].iter().enumerate()
                        {
                            let source = &self.element_sources[batch.start + rel];
                            if source.is_empty() {
                                continue;
                            }
                            let path_i = u32::try_from(rel).expect("path index");
                            let mut slot = 0;
                            for &[first, end] in &self.input_runs[runs.clone()] {
                                self.elements.extend(
                                    source[first as usize..end as usize].iter().map(|&element| {
                                        let mut element = element;
                                        element.head[2] = path_i;
                                        element.head[3] = slot;
                                        slot += element.head[1];
                                        element
                                    }),
                                );
                            }
                        }
                        SliceSrc::Packed(start..self.elements.len())
                    }
                } else {
                    SliceSrc::Empty
                };

                let stroke_total = params[18];
                let stroke_src = if stroke_total > 0 {
                    let direct_stroke = batch.end - batch.start == 1
                        && self.record_runs[batch.start].len() == 1
                        && self.input_runs[self.record_runs[batch.start].start]
                            == [
                                0,
                                u32::try_from(self.stroke_sources[batch.start].len())
                                    .expect("stroke records fit u32"),
                            ];
                    if direct_stroke {
                        self.paths[batch.start][36] = 0;
                        SliceSrc::Direct(batch.start)
                    } else {
                        let start = self.strokes.len();
                        for (rel, runs) in
                            self.record_runs[batch.start..batch.end].iter().enumerate()
                        {
                            let source = &self.stroke_sources[batch.start + rel];
                            if source.is_empty() {
                                continue;
                            }
                            let path_i = u32::try_from(rel).expect("path index");
                            let path_first = self.strokes.len() - start;
                            self.paths[batch.start + rel][36] =
                                u32::try_from(path_first).expect("stroke records fit u32");
                            let mut slot = 0;
                            for &[first, end] in &self.input_runs[runs.clone()] {
                                let at = u32::try_from((self.strokes.len() - start) - path_first)
                                    .expect("stroke records fit u32");
                                let relink = |link: u32| {
                                    if link == u32::MAX {
                                        link
                                    } else {
                                        link - first * SLOTS + at * SLOTS
                                    }
                                };
                                self.strokes.extend(
                                    source[first as usize..end as usize].iter().map(|&record| {
                                        let mut record = record;
                                        record.head[2] = path_i;
                                        record.head[3] = slot;
                                        slot += record.head[1];
                                        record.link = record.link.map(relink);
                                        record
                                    }),
                                );
                            }
                        }
                        SliceSrc::Packed(start..self.strokes.len())
                    }
                } else {
                    SliceSrc::Empty
                };

                let seeded_start = seeded_all.len();
                for (rel, path) in self.paths[batch.start..batch.end].iter().enumerate() {
                    if path[CONTINUES_WORD] != 0 {
                        seeded_all.push((
                            u64::from(path[14] - BLOCK_HEADER_WORDS) * 4,
                            (rel * PATH_WORDS * 4) as u64 + SEEDED_COUNTERS,
                        ));
                    }
                }
                let Ok(clear_work_bytes) = usize::try_from(clear_bytes) else {
                    return super::FastEncode::Skipped;
                };
                prep_batches.push(PrepBatch {
                    params,
                    elem_src,
                    stroke_src,
                    path_range: batch.start..batch.end,
                    clear_work_bytes,
                    element_total: params[0],
                    stroke_total,
                    seg_total: batch.seg_total,
                    strip_total: params[2],
                    tile_total: params[4],
                    path_count: params[3],
                    uses_bins,
                    seeded_range: seeded_start..seeded_all.len(),
                });
            }
        }

        let compaction = if let Some(comp) = &self.compaction {
            let Some(source_raw) = comp.source_mtl.as_ref() else {
                return super::FastEncode::Skipped;
            };
            let source_mtl = source_raw.0.as_ref();
            let in_place = self.arena.buffer.as_ref() == Some(&comp.source);
            let bounce = if in_place {
                let Some(b) = self.arena.bounce_mtl.as_ref() else {
                    return super::FastEncode::Skipped;
                };
                Some(b.0.as_ref())
            } else {
                None
            };
            let retire_source = if in_place {
                None
            } else {
                Some(source_raw.0.clone())
            };
            Some(MetalCovCompaction {
                source: source_mtl,
                bounce,
                copies: &comp.copies,
                retire_source,
            })
        } else {
            None
        };

        let scratch = if prep_batches.is_empty() {
            None
        } else {
            let Some(m) = self.buffers.as_ref().and_then(|b| b.mtl.as_ref()) else {
                return super::FastEncode::Skipped;
            };
            let Some(coverage) = m.coverage.as_ref().map(|b| b.0.as_ref()) else {
                return super::FastEncode::Skipped;
            };
            let Some(work) = m.work.as_ref().map(|b| b.0.as_ref()) else {
                return super::FastEncode::Skipped;
            };
            Some(MetalCovScratch {
                params: m.params.0.as_ref(),
                elements: m.elements.0.as_ref(),
                paths: m.paths.0.as_ref(),
                segments: m.segments.0.as_ref(),
                coverage,
                strokes: m.strokes.0.as_ref(),
                args: m.args.0.as_ref(),
                work,
            })
        };

        let mut bases = Vec::with_capacity(self.draws.len());
        let mut draw_count_copies = Vec::with_capacity(self.draws.len());
        for (index, draw) in self.draws.iter().enumerate() {
            let base = self
                .entries
                .get_in_bucket(draw.bucket, &draw.key)
                .expect("drawn entry exists")
                .base;
            bases.push(base);
            let count_word = u64::from(base) * 4;
            let record = index as u64 * u64::from(ARGS_WORDS) * 4;
            draw_count_copies.push((record, count_word));
        }

        // Single-entry miss in a large arena: schedule a 12-byte async header
        // copy so `settle()` can right-size the arena once this CB finishes.
        let shrink_target = if self.has_misses()
            && self.entries.len() == 1
            && u64::from(self.arena.words) * 4 >= ASYNC_SHRINK_MIN_SAVED_BYTES
        {
            self.entries
                .iter()
                .next()
                .filter(|(_, _, e)| e.base == 0)
                .map(|(bucket, key, _)| (bucket, key))
        } else {
            None
        };
        let shrink_buf = shrink_target.and_then(|_| {
            self.header_rb_pool
                .take()
                .or_else(|| fast.create_shared_buffer(16).map(RawMtlBuffer))
        });
        let shrink_ready = shrink_buf.as_ref().map(|_| Arc::new(AtomicU8::new(0)));

        let metal_batches: Vec<MetalCovBatch<'_>> = prep_batches
            .iter()
            .map(|b| {
                let elements: &[u8] = match &b.elem_src {
                    SliceSrc::Empty => &[],
                    SliceSrc::Direct(i) => bytemuck::cast_slice(&self.element_sources[*i]),
                    SliceSrc::Packed(r) => bytemuck::cast_slice(&self.elements[r.clone()]),
                };
                let strokes: &[u8] = match &b.stroke_src {
                    SliceSrc::Empty => &[],
                    SliceSrc::Direct(i) => bytemuck::cast_slice(&self.stroke_sources[*i]),
                    SliceSrc::Packed(r) => bytemuck::cast_slice(&self.strokes[r.clone()]),
                };
                MetalCovBatch {
                    params: bytemuck::cast_slice(&b.params),
                    elements,
                    strokes,
                    paths: bytemuck::cast_slice(self.paths[b.path_range.clone()].as_flattened()),
                    clear_work_bytes: b.clear_work_bytes,
                    element_total: b.element_total,
                    stroke_total: b.stroke_total,
                    seg_total: b.seg_total,
                    strip_total: b.strip_total,
                    tile_total: b.tile_total,
                    path_count: b.path_count,
                    uses_bins: b.uses_bins,
                    seeded_counters: &seeded_all[b.seeded_range.clone()],
                }
            })
            .collect();

        let header_readback = shrink_buf
            .as_ref()
            .zip(shrink_ready.as_ref())
            .map(|(buf, flag)| (0u64, buf.0.as_ref(), Arc::clone(flag)));
        let miss_done = self.has_misses().then(|| Arc::new(AtomicU8::new(0)));

        let plan = MetalCovPrologue {
            arena: arena_mtl,
            draws: draws_mtl,
            compaction,
            scratch,
            batches: &metal_batches,
            draw_args: bytemuck::cast_slice(&self.draw_args),
            draw_count_copies: &draw_count_copies,
            header_readback,
            done_flag: miss_done.clone(),
            args_tiles: ARGS_TILES as usize,
            args_complex_edges: ARGS_COMPLEX_EDGES as usize,
            args_complex_pix: ARGS_COMPLEX_PIX as usize,
            args_partial: u64::from(ARGS_PARTIAL),
            args_normal: u64::from(ARGS_NORMAL),
        };

        let result = fast.encode_gpu_cov_prologue(encoder, &plan, timestamps);
        if matches!(result, super::FastEncode::Skipped) {
            if let Some(buf) = shrink_buf {
                self.header_rb_pool = Some(buf);
            }
            return super::FastEncode::Skipped;
        }

        self.encoded = true;
        self.work_dirty_prefix_bytes = dirty_prefix;
        self.draws_synced = Some((self.arena.generation, self.draw_args.clone(), bases));
        if let Some(done) = miss_done {
            self.last_miss_done = Some(done);
        }
        if let (Some((bucket, key)), Some(header_buf), Some(ready)) =
            (shrink_target, shrink_buf, shrink_ready)
        {
            self.pending_shrink = Some(PendingArenaShrink {
                key,
                bucket,
                arena_gen: self.arena.generation,
                header_buf,
                ready,
            });
        }
        result
    }

    /// Record the frame's coverage prologue on the encoder — a pending
    /// compaction's copies, the miss dispatch that fills each new
    /// block, then one 4-byte copy per phase record feeding the count
    /// words `prepare_cells` wrote. A frame whose draws are all hits
    /// records no compute at all. Idempotent per frame.
    pub fn record_prologue(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        delivery: crate::render::shaders::ShaderDelivery,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        if self.encoded || !self.has_draws() {
            return;
        }
        self.encoded = true;
        if !self.has_misses() && self.compaction.is_none() && self.draws_already_synced() {
            return;
        }
        let arena = self.arena.buffer().expect("coverage arena sized").clone();
        if let Some(compaction) = &self.compaction {
            if compaction.source == arena {
                let bounce = self.arena.bounce.as_ref().expect("ensure sized the bounce");
                record_in_place(encoder, &arena, &compaction.copies, bounce);
            } else {
                for &(src, dst, len) in &compaction.copies {
                    encoder.copy_buffer_to_buffer(&compaction.source, src, &arena, dst, len);
                }
            }
        }
        if self.has_misses() {
            let timestamp_writes = timestamp_writes.map(|writes| {
                (
                    writes.query_set,
                    writes.beginning_of_pass_write_index,
                    writes.end_of_pass_write_index,
                )
            });
            for index in 0..=self.batches.len() {
                let batch = self.batches.get(index).copied().unwrap_or(self.batch);
                // The first batch's pass opens the timing and the last one
                // closes it; a batch between them writes no timestamp, and
                // a pass given timestamp writes must carry an index.
                let timestamps = timestamp_writes.and_then(|(query_set, beginning, end)| {
                    let beginning = beginning.filter(|_| index == 0);
                    let end = end.filter(|_| index == self.batches.len());
                    (beginning.is_some() || end.is_some()).then_some(
                        wgpu::ComputePassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: beginning,
                            end_of_pass_write_index: end,
                        },
                    )
                });
                self.dispatch(device, queue, batch, encoder, delivery, timestamps);
            }
        }
        let draws_buffer = self.draws_buffer.clone().expect("draws buffer");
        queue.write_buffer(&draws_buffer, 0, bytemuck::cast_slice(&self.draw_args));
        // Each phase's instance count is the block's count word,
        // finalized once `finalize_headers` ran.
        let mut bases = Vec::with_capacity(self.draws.len());
        for (index, draw) in self.draws.iter().enumerate() {
            let base = self
                .entries
                .get_in_bucket(draw.bucket, &draw.key)
                .expect("drawn entry exists")
                .base;
            bases.push(base);
            let count_word = u64::from(base) * 4;
            let record = index as u64 * u64::from(ARGS_WORDS) * 4;
            for offset in [4, u64::from(ARGS_PARTIAL) + 4, u64::from(ARGS_NORMAL) + 4] {
                encoder.copy_buffer_to_buffer(
                    &arena,
                    count_word,
                    &draws_buffer,
                    record + offset,
                    4,
                );
            }
        }
        self.draws_synced = Some((self.arena.generation, self.draw_args.clone(), bases));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "grows and caches the nine GPU coverage scratch buffers and Metal handles together"
    )]
    fn size_buffers(&mut self, device: &wgpu::Device, sizes: [u64; 7]) -> Result<(), RenderError> {
        // Batching holds every scratch buffer to the binding limit, the
        // device's hard bound. A buffer retained from an earlier frame is
        // kept while it is large enough, so only a frame that needs more
        // than any before it allocates.
        if sizes.into_iter().any(|size| size > self.limit.bytes) {
            return Err(RenderError::Unsupported(
                "GPU coverage input exceeds device buffer limit",
            ));
        }
        self.scratch_used = self.frame_time;
        let sizes = allocation_sizes(sizes);
        let limit = self.limit.bytes;
        // Fast path: if all existing buffers already satisfy the required sizes,
        // keep them untouched without touching `buffers_gen` or `cached_binds`.
        if let Some(prev) = self.buffers.as_ref()
            && prev.params.size() >= PARAMS_BLOCKS * u64::from(PARAMS_STRIDE)
            && prev.coverage.as_ref().is_some_and(|b| b.size() >= sizes[0])
            && prev.elements.size() >= sizes[1]
            && prev.strokes.size() >= sizes[2]
            && prev.paths.size() >= sizes[3]
            && prev.segments.size() >= sizes[4]
            && prev.args.size() >= DISPATCH_ARGS_WORDS * 4
            && prev.work.as_ref().is_some_and(|b| b.size() >= sizes[6])
        {
            self.generation_bytes = scratch_bytes(sizes, None, limit);
            return Ok(());
        }
        let previous = self.buffers.as_ref();
        let prev_work_size = previous
            .and_then(|b| b.work.as_ref())
            .map(wgpu::Buffer::size);
        // Tests read the buffers back; the runtime never does.
        let storage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | if cfg!(test) {
                wgpu::BufferUsages::COPY_SRC
            } else {
                wgpu::BufferUsages::empty()
            };
        #[cfg(target_vendor = "apple")]
        {
            let prev_mtl = previous.and_then(|b| b.mtl.as_ref());
            let (work, work_mtl) = grown_metal_buffer(
                device,
                previous.and_then(|b| b.work.as_ref()),
                prev_mtl.and_then(|m| m.work.as_ref()),
                "cov work",
                (sizes[6], limit),
                storage,
            );
            if prev_work_size != Some(work.size()) {
                self.work_dirty_prefix_bytes = 0;
            }
            let (params, params_mtl) = sized_metal_buffer(
                device,
                previous.map(|b| &b.params),
                prev_mtl.map(|m| &m.params),
                "cov params",
                PARAMS_BLOCKS * u64::from(PARAMS_STRIDE),
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );
            let (elements, elements_mtl) = grown_metal_buffer(
                device,
                previous.map(|b| &b.elements),
                prev_mtl.map(|m| &m.elements),
                "cov elements",
                (sizes[1], limit),
                storage,
            );
            let (paths, paths_mtl) = grown_metal_buffer(
                device,
                previous.map(|b| &b.paths),
                prev_mtl.map(|m| &m.paths),
                "cov paths",
                (sizes[3], limit),
                storage,
            );
            let (segments, segments_mtl) = grown_metal_buffer(
                device,
                previous.map(|b| &b.segments),
                prev_mtl.map(|m| &m.segments),
                "cov segments",
                (sizes[4], limit),
                storage,
            );
            let (coverage, coverage_mtl) = grown_metal_buffer(
                device,
                previous.and_then(|b| b.coverage.as_ref()),
                prev_mtl.and_then(|m| m.coverage.as_ref()),
                "cov scratch",
                (sizes[0], limit),
                storage,
            );
            let (strokes, strokes_mtl) = grown_metal_buffer(
                device,
                previous.map(|b| &b.strokes),
                prev_mtl.map(|m| &m.strokes),
                "cov strokes",
                (sizes[2], limit),
                storage,
            );
            let (args, args_mtl) = sized_metal_buffer(
                device,
                previous.map(|b| &b.args),
                prev_mtl.map(|m| &m.args),
                "cov args",
                DISPATCH_ARGS_WORDS * 4,
                storage | wgpu::BufferUsages::INDIRECT,
            );
            let mtl = match (
                params_mtl,
                elements_mtl,
                paths_mtl,
                segments_mtl,
                coverage_mtl,
                strokes_mtl,
                args_mtl,
                work_mtl,
            ) {
                (
                    Some(params),
                    Some(elements),
                    Some(paths),
                    Some(segments),
                    Some(coverage),
                    Some(strokes),
                    Some(args),
                    Some(work),
                ) => Some(MetalBuffers {
                    params,
                    elements,
                    paths,
                    segments,
                    coverage: Some(coverage),
                    strokes,
                    args,
                    work: Some(work),
                }),
                _ => None,
            };
            self.buffers = Some(Buffers {
                params,
                elements,
                paths,
                segments,
                coverage: Some(coverage),
                strokes,
                args,
                work: Some(work),
                mtl,
            });
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let work = grown_buffer(
                device,
                previous.and_then(|b| b.work.as_ref()),
                "cov work",
                (sizes[6], limit),
                storage,
            );
            if prev_work_size != Some(work.size()) {
                self.work_dirty_prefix_bytes = 0;
            }
            self.buffers = Some(Buffers {
                params: sized_buffer(
                    device,
                    previous.map(|b| &b.params),
                    "cov params",
                    PARAMS_BLOCKS * u64::from(PARAMS_STRIDE),
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                ),
                elements: grown_buffer(
                    device,
                    previous.map(|b| &b.elements),
                    "cov elements",
                    (sizes[1], limit),
                    storage,
                ),
                paths: grown_buffer(
                    device,
                    previous.map(|b| &b.paths),
                    "cov paths",
                    (sizes[3], limit),
                    storage,
                ),
                segments: grown_buffer(
                    device,
                    previous.map(|b| &b.segments),
                    "cov segments",
                    (sizes[4], limit),
                    storage,
                ),
                coverage: Some(grown_buffer(
                    device,
                    previous.and_then(|b| b.coverage.as_ref()),
                    "cov scratch",
                    (sizes[0], limit),
                    storage,
                )),
                strokes: grown_buffer(
                    device,
                    previous.map(|b| &b.strokes),
                    "cov strokes",
                    (sizes[2], limit),
                    storage,
                ),
                args: sized_buffer(
                    device,
                    previous.map(|b| &b.args),
                    "cov args",
                    DISPATCH_ARGS_WORDS * 4,
                    storage | wgpu::BufferUsages::INDIRECT,
                ),
                work: Some(work),
            });
        }
        self.buffers_gen += 1;
        self.cached_binds = None;
        // What a fresh allocation of this working set takes once it is
        // released, not the grown buffers' slack.
        self.generation_bytes = scratch_bytes(sizes, None, limit);

        Ok(())
    }

    /// Record the dispatch set on the encoder — coverage clearing,
    /// then the sparse coverage kernels, batching every routed path of the frame
    /// (decision S2).
    #[expect(
        clippy::too_many_lines,
        reason = "one ordered compute dispatch sequence and its output resources"
    )]
    fn dispatch(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        batch: Batch,
        encoder: &mut wgpu::CommandEncoder,
        delivery: crate::render::shaders::ShaderDelivery,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let plan = BatchPlan::new(batch);
        let BatchPlan {
            params,
            work_clear_bytes,
            uses_bins,
            ..
        } = plan;
        self.ensure_pipes(device, delivery, batch, uses_bins);
        let strip_total = params[2];
        let path_count = params[3];
        let tile_total = params[4];
        let stroke_total = params[18];
        let dash_total = params[19];
        let dash_blocks = params[21];
        let single_batch = self.batches.is_empty();
        let buffers = self.buffers.as_ref().expect("coverage buffers sized");

        let mut upload = (!single_batch).then(|| BatchUpload::new(self.staging_chunk()));
        let mut stage_write = |target: &wgpu::Buffer, offset: u64, bytes: &[u8]| {
            if bytes.is_empty() {
                return;
            }
            if let Some(batch_upload) = upload.as_mut() {
                batch_upload.write_buffer(target, offset, bytes);
            } else {
                queue.write_buffer(target, offset, bytes);
            }
        };

        stage_write(&buffers.params, 0, bytemuck::cast_slice(&params));
        // The two scan operations of the dash passes read their operation
        // from a block of their own (design section 7.4.2).
        if dash_total > 0 {
            for op in 0..2 {
                let mut block = params;
                block[22] = op;
                stage_write(
                    &buffers.params,
                    u64::from((SCAN_PARAMS_BLOCK + op) * PARAMS_STRIDE),
                    bytemuck::cast_slice(&block),
                );
            }
        }

        // Upload curve elements: zero-copy fast path for a single un-sliced fill.
        if batch.element_total > 0 {
            let direct_fill = batch.end - batch.start == 1
                && self.record_runs[batch.start].len() == 1
                && self.input_runs[self.record_runs[batch.start].start]
                    == [
                        0,
                        u32::try_from(self.element_sources[batch.start].len())
                            .expect("elements fit u32"),
                    ];
            if direct_fill {
                let src = &self.element_sources[batch.start];
                stage_write(&buffers.elements, 0, bytemuck::cast_slice(src));
            } else {
                self.elements.clear();
                for (index, runs) in self.record_runs[batch.start..batch.end].iter().enumerate() {
                    let source = &self.element_sources[batch.start + index];
                    if source.is_empty() {
                        continue;
                    }
                    let path_i = u32::try_from(index).expect("path index");
                    let mut slot = 0;
                    for &[first, end] in &self.input_runs[runs.clone()] {
                        self.elements
                            .extend(source[first as usize..end as usize].iter().map(|&element| {
                                let mut element = element;
                                element.head[2] = path_i;
                                element.head[3] = slot;
                                slot += element.head[1];
                                element
                            }));
                    }
                }
                stage_write(&buffers.elements, 0, bytemuck::cast_slice(&self.elements));
            }
        }

        // Upload stroke records: zero-copy fast path for a single un-sliced
        // undashed stroke whose records already carry `head[2] = 0`, `head[3] = slot`,
        // and 0-based vertex links.
        if stroke_total > 0 {
            let direct_stroke = dash_total == 0
                && batch.end - batch.start == 1
                && self.record_runs[batch.start].len() == 1
                && self.input_runs[self.record_runs[batch.start].start]
                    == [
                        0,
                        u32::try_from(self.stroke_sources[batch.start].len())
                            .expect("stroke records fit u32"),
                    ];
            if direct_stroke {
                self.paths[batch.start][36] = 0;
                let src = &self.stroke_sources[batch.start];
                stage_write(&buffers.strokes, 0, bytemuck::cast_slice(src));
            } else {
                self.strokes.clear();
                self.dashes.clear();
                for dashed in [false, true] {
                    for (index, runs) in self.record_runs[batch.start..batch.end].iter().enumerate()
                    {
                        let source = &self.stroke_sources[batch.start + index];
                        if source.is_empty()
                            || self.dash_sources[batch.start + index].is_some() != dashed
                        {
                            continue;
                        }
                        let path_i = u32::try_from(index).expect("path index");
                        let path_first = self.strokes.len();
                        self.paths[batch.start + index][36] =
                            u32::try_from(path_first).expect("stroke records fit u32");
                        let mut slot = 0;
                        for &[first, end] in &self.input_runs[runs.clone()] {
                            let at = u32::try_from(self.strokes.len() - path_first)
                                .expect("stroke records fit u32");
                            let relink = |link: u32| {
                                if link == u32::MAX {
                                    link
                                } else {
                                    link - first * SLOTS + at * SLOTS
                                }
                            };
                            self.strokes
                                .extend(source[first as usize..end as usize].iter().map(
                                    |&record| {
                                        let mut record = record;
                                        record.head[2] = path_i;
                                        record.head[3] = slot;
                                        slot += record.head[1];
                                        record.link = record.link.map(relink);
                                        if dashed {
                                            record.aux[2] = record.aux[2] - first + at;
                                            record.aux[3] = record.aux[3] - first + at;
                                        }
                                        record
                                    },
                                ));
                        }
                    }
                }
                for dash in self.dash_sources[batch.start..batch.end].iter().flatten() {
                    for &[integer, fraction] in &*dash.cum {
                        self.dashes.extend([integer, fraction]);
                    }
                }
                stage_write(&buffers.strokes, 0, bytemuck::cast_slice(&self.strokes));
                stage_write(
                    &buffers.strokes,
                    self.strokes.len() as u64 * std::mem::size_of::<GpuStrokeRecord>() as u64,
                    bytemuck::cast_slice(&self.dashes),
                );
            }
        }

        stage_write(
            &buffers.paths,
            0,
            bytemuck::cast_slice(self.paths[batch.start..batch.end].as_flattened()),
        );
        if let Some(batch_upload) = upload {
            self.uploads.extend(batch_upload.finish(device, encoder));
        }

        // Clear only the header + row_winding + nonempty + word_base + strip_meta
        // prefix of `work` (and any previous batch's larger prefix); `col_count`,
        // `col_delta`, and `complex_area` self-clean to 0 in `emit_tiles` and
        // `finalize_complex_cols`.
        let buffers_work = buffers.work.as_ref().expect("coverage work buffer sized");
        let buffers_coverage = buffers
            .coverage
            .as_ref()
            .expect("coverage scratch buffer sized");
        let clear_bytes = work_clear_bytes
            .max(self.work_dirty_prefix_bytes)
            .min(buffers_work.size());
        encoder.clear_buffer(buffers_work, 0, Some(clear_bytes));
        self.work_dirty_prefix_bytes = work_clear_bytes;

        let arena = self.arena.buffer().expect("coverage arena sized");
        // A continuing slice's counters start where its predecessor's
        // `finalize_headers`, in an earlier batch of this encoder, left them in
        // the block header (water-rs/waterui#4108).
        for (index, path) in self.paths[batch.start..batch.end].iter().enumerate() {
            if path[CONTINUES_WORD] != 0 {
                encoder.copy_buffer_to_buffer(
                    arena,
                    u64::from(path[14] - BLOCK_HEADER_WORDS) * 4,
                    &buffers.paths,
                    (index * PATH_WORDS * 4) as u64 + SEEDED_COUNTERS,
                    12,
                );
            }
        }

        let arena_gen = self.arena.generation;
        let buffers_gen = self.buffers_gen;
        let needs_bind = !matches!(
            &self.cached_binds,
            Some((bg, ag, _, _)) if *bg == buffers_gen && *ag == arena_gen
        );
        if needs_bind {
            let layout = self.layout.as_ref().expect("coverage layout");
            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &buffers.params,
                        offset: 0,
                        size: wgpu::BufferSize::new(PARAMS_WORDS as u64 * 4),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers.elements.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffers.paths.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: buffers.segments.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: buffers_coverage.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: arena.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: buffers_work.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: buffers.strokes.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: buffers.args.as_entire_binding(),
                },
            ];
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("gpu coverage"),
                layout,
                entries: &entries[..8],
            });
            let args_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("gpu coverage argument writes"),
                layout: self.args_layout.as_ref().expect("coverage argument layout"),
                entries: &entries,
            });
            self.cached_binds = Some((buffers_gen, arena_gen, bind, args_bind));
        }
        let (_, _, bind, args_bind) = self.cached_binds.as_ref().expect("cached coverage binds");
        let pipes = self.pipes.as_ref().expect("coverage pipelines");
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("gpu coverage"),
                timestamp_writes,
            });
            let dispatch = |pass: &mut wgpu::ComputePass<'_>, n: u32| {
                let groups = n.div_ceil(WORKGROUP);
                pass.dispatch_workgroups(groups.min(256), groups.div_ceil(256), 1);
            };
            pass.set_bind_group(0, bind, &[0]);
            if batch.element_total > 0 {
                pass.set_pipeline(pipes.flatten.as_ref().expect("flatten pipeline prepared"));
                dispatch(&mut pass, params[0]);
            }
            if stroke_total > dash_total {
                let pipes = pipes.strokes.as_ref().expect("stroke pipelines prepared");
                pass.set_pipeline(&pipes.stroke_emit);
                dispatch(&mut pass, stroke_total);
            }
            if dash_total > 0 {
                let pipes = pipes.dashes.as_ref().expect("dash pipelines prepared");
                let scan = |pass: &mut wgpu::ComputePass<'_>, op: u32| {
                    pass.set_bind_group(0, bind, &[(SCAN_PARAMS_BLOCK + op) * PARAMS_STRIDE]);
                    pass.set_pipeline(&pipes.dash_scan_reduce);
                    dispatch(pass, dash_blocks * WORKGROUP);
                    pass.set_pipeline(&pipes.dash_scan_blocks);
                    pass.dispatch_workgroups(1, 1, 1);
                    pass.set_pipeline(&pipes.dash_scan_apply);
                    dispatch(pass, dash_blocks * WORKGROUP);
                    pass.set_bind_group(0, bind, &[0]);
                };
                pass.set_pipeline(&pipes.dash_length);
                dispatch(&mut pass, dash_total);
                scan(&mut pass, 0);
                pass.set_pipeline(&pipes.dash_fragments);
                dispatch(&mut pass, dash_total);
                scan(&mut pass, 1);
                pass.set_bind_group(0, args_bind, &[0]);
                pass.set_pipeline(&pipes.dash_args);
                pass.dispatch_workgroups(1, 1, 1);
                pass.set_bind_group(0, bind, &[0]);
                pass.set_pipeline(&pipes.dash_emit);
                pass.dispatch_workgroups_indirect(&buffers.args, ARGS_DASH);
            }
            if uses_bins {
                if batch.element_total > 0 || stroke_total > dash_total {
                    pass.set_pipeline(&pipes.bins.as_ref().expect("bin pipelines prepared").bin);
                    dispatch(&mut pass, batch.seg_total.div_ceil(8));
                }
                if dash_total > 0 {
                    let pipes = pipes.dashes.as_ref().expect("dash pipelines prepared");
                    pass.set_pipeline(&pipes.bin_dashes);
                    pass.dispatch_workgroups_indirect(&buffers.args, ARGS_DASH);
                }
            } else if batch.seg_total > 0 {
                pass.set_pipeline(
                    pipes
                        .emit_fragments_direct
                        .as_ref()
                        .expect("direct fragment pipeline prepared"),
                );
                dispatch(&mut pass, batch.seg_total);
            }
            #[cfg(test)]
            if let Some((dst, len)) = self.stroke_snapshot.clone() {
                drop(pass);
                encoder.copy_buffer_to_buffer(buffers_coverage, 0, &dst, 0, len);
                pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("gpu coverage (post-snapshot)"),
                    timestamp_writes: None,
                });
                pass.set_bind_group(0, bind, &[0]);
            }
            if uses_bins {
                let bin_pipes = pipes.bins.as_ref().expect("bin pipelines prepared");
                pass.set_bind_group(0, args_bind, &[0]);
                pass.set_pipeline(&bin_pipes.prepare_dispatch);
                pass.dispatch_workgroups(1, 1, 1);
                pass.set_bind_group(0, bind, &[0]);
                pass.set_pipeline(&bin_pipes.fragment_bins);
                pass.dispatch_workgroups_indirect(&buffers.args, 0);
            }
            if strip_total > 0 {
                pass.set_pipeline(&pipes.prefix_strips);
                let groups = strip_total.div_ceil(32);
                pass.dispatch_workgroups(groups.min(256), groups.div_ceil(256), 1);
            }
            if tile_total > 0 {
                pass.set_bind_group(0, args_bind, &[0]);
                pass.set_pipeline(&pipes.prepare_tiles);
                pass.dispatch_workgroups(1, 1, 1);
                pass.set_bind_group(0, bind, &[0]);
                pass.set_pipeline(&pipes.tile_solve_and_emit);
                pass.dispatch_workgroups_indirect(&buffers.args, ARGS_TILES);
                pass.set_bind_group(0, args_bind, &[0]);
                pass.set_pipeline(&pipes.prepare_complex);
                pass.dispatch_workgroups(1, 1, 1);
                pass.set_bind_group(0, bind, &[0]);
                pass.set_pipeline(&pipes.integrate_complex_edges);
                pass.dispatch_workgroups_indirect(&buffers.args, ARGS_COMPLEX_EDGES);
                pass.set_pipeline(&pipes.finalize_complex_pixels);
                pass.dispatch_workgroups_indirect(&buffers.args, ARGS_COMPLEX_PIX);
            }
            if path_count > 0 {
                pass.set_pipeline(&pipes.finalize_headers);
                dispatch(&mut pass, path_count);
            }
        }
    }

    /// Build only the kernel families this batch dispatches.
    fn ensure_pipes(
        &mut self,
        device: &wgpu::Device,
        delivery: crate::render::shaders::ShaderDelivery,
        batch: Batch,
        uses_bins: bool,
    ) {
        let need_direct = !uses_bins && batch.seg_total > 0;
        if self.pipes.as_ref().is_some_and(|pipes| {
            (batch.element_total == 0 || pipes.flatten.is_some())
                && (!need_direct || pipes.emit_fragments_direct.is_some())
                && (!uses_bins || pipes.bins.is_some())
                && (batch.stroke_total == 0 || pipes.strokes.is_some())
                && (batch.dash_total == 0 || pipes.dashes.is_some())
        }) {
            return;
        }
        let layout = self.layout.get_or_insert_with(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("gpu coverage"),
                entries: &super::layout_entries(bindings::COVERAGE_MAIN_GROUP0),
            })
        });
        let args_layout = self.args_layout.get_or_insert_with(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("gpu coverage argument writes"),
                entries: &super::layout_entries(bindings::COVERAGE_GROUP0),
            })
        });
        let pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gpu coverage"),
            bind_group_layouts: &[Some(layout)],
            immediate_size: 0,
        });
        let args_pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gpu coverage argument writes"),
            bind_group_layouts: &[Some(args_layout)],
            immediate_size: 0,
        });
        let programs = delivery.coverage_programs_for(device, batch.dash_total > 0);
        let make = |entry| {
            let program = programs
                .iter()
                .find(|program| program.entry == entry)
                .expect("coverage kernel has a shader program");
            let layout = match program.layout {
                super::programs::ComputeLayout::CoverageMain => &pipe_layout,
                super::programs::ComputeLayout::CoverageArguments => &args_pipe_layout,
            };
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(layout),
                module: &program.module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: self.cache.handle.as_ref(),
            })
        };
        let pipes = self.pipes.get_or_insert_with(|| Pipes {
            prepare_tiles: make("prepare_tiles"),
            prepare_complex: make("prepare_complex"),
            prefix_strips: make("prefix_strips"),
            tile_solve_and_emit: make("tile_solve_and_emit"),
            integrate_complex_edges: make("integrate_complex_edges"),
            finalize_complex_pixels: make("finalize_complex_pixels"),
            finalize_headers: make("finalize_headers"),
            flatten: None,
            emit_fragments_direct: None,
            bins: None,
            strokes: None,
            dashes: None,
        });
        if batch.element_total > 0 {
            pipes.flatten.get_or_insert_with(|| make("flatten"));
        }
        if need_direct {
            pipes
                .emit_fragments_direct
                .get_or_insert_with(|| make("emit_fragments_direct"));
        }
        if uses_bins {
            pipes.bins.get_or_insert_with(|| BinPipes {
                prepare_dispatch: make("prepare_dispatch"),
                bin: make("bin"),
                fragment_bins: make("fragment_bins"),
            });
        }
        if batch.stroke_total > 0 {
            pipes.strokes.get_or_insert_with(|| StrokePipes {
                stroke_emit: make("stroke_emit"),
            });
        }
        if batch.dash_total > 0 {
            pipes.dashes.get_or_insert_with(|| DashPipes {
                dash_length: make("dash_length"),
                dash_scan_reduce: make("dash_scan_reduce"),
                dash_scan_blocks: make("dash_scan_blocks"),
                dash_scan_apply: make("dash_scan_apply"),
                dash_fragments: make("dash_fragments"),
                dash_args: make("dash_args"),
                dash_emit: make("dash_emit"),
                bin_dashes: make("bin_dashes"),
            });
        }
        self.cache.persist();
    }
}

/// A batch's uploads, recorded as copies between its compute passes, since
/// batches share their destinations. The bytes are staged in chunks of at
/// most `chunk` bytes ([`GpuCoverage::staging_chunk`]: the allocator's
/// suballocation block, within the binding limit), a write that does not
/// fit the current chunk filling it and continuing in the next, so every
/// staging buffer suballocates from retained device memory instead of
/// being a dedicated allocation each frame (water-rs/waterui#4174).
struct BatchUpload {
    chunk: u64,
    chunks: Vec<Vec<u8>>,
    /// `(target, target offset, chunk, chunk offset, size)`.
    copies: Vec<(wgpu::Buffer, u64, usize, u64, u64)>,
}

impl BatchUpload {
    const fn new(chunk: u64) -> Self {
        Self {
            chunk,
            chunks: Vec::new(),
            copies: Vec::new(),
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "a chunk's room is below the chunk size, which is a buffer size"
    )]
    fn write_buffer(&mut self, target: &wgpu::Buffer, mut offset: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self
                .chunks
                .last()
                .is_none_or(|last| last.len() as u64 >= self.chunk)
            {
                self.chunks.push(Vec::new());
            }
            let index = self.chunks.len() - 1;
            let staged = &mut self.chunks[index];
            let room = (self.chunk - staged.len() as u64) as usize;
            let (piece, rest) = bytes.split_at(room.min(bytes.len()));
            let source_offset = staged.len() as u64;
            staged.extend_from_slice(piece);
            self.copies.push((
                target.clone(),
                offset,
                index,
                source_offset,
                piece.len() as u64,
            ));
            offset += piece.len() as u64;
            bytes = rest;
        }
    }

    fn finish(
        self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Vec<wgpu::Buffer> {
        let sources: Vec<_> = self
            .chunks
            .iter()
            .map(|bytes| {
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("coverage batch upload"),
                    contents: bytes,
                    usage: wgpu::BufferUsages::COPY_SRC,
                })
            })
            .collect();
        for (target, offset, chunk, source_offset, size) in self.copies {
            encoder.copy_buffer_to_buffer(&sources[chunk], source_offset, &target, offset, size);
        }
        sources
    }
}

struct BatchPlan {
    params: [u32; PARAMS_WORDS],
    #[cfg(test)]
    sizes: [u64; 7],
    /// Leading bytes of `buffers.work` to clear: 5-word header + `row_winding` + `tile_nonempty`.
    work_clear_bytes: u64,
    uses_bins: bool,
}

impl BatchPlan {
    fn sizes(batch: Batch) -> [u64; 7] {
        debug_assert_eq!(batch.bound.scratch, batch.totals.coverage_words() * 4);
        let scratch_bytes = batch.bound.scratch;
        let strokes_bytes = (u64::from(batch.stroke_total) * u64::from(RECORD_WORDS)
            + u64::from(batch.dash_table_words))
            * 4;
        let work_words = u64::from(WORK_HEADER_WORDS)
            + u64::from(batch.row_total)
            + u64::from(batch.totals.tiles.div_ceil(32))
            + u64::from(batch.totals.tiles) * 5
            + u64::from(batch.totals.fragments / 3);
        let work_bytes = work_words * 4;
        [
            scratch_bytes,
            u64::from(batch.element_total) * 48,
            strokes_bytes,
            (batch.end - batch.start) as u64 * PATH_WORDS as u64 * 4,
            u64::from(batch.seg_total) * 16,
            DISPATCH_ARGS_WORDS * 4,
            work_bytes,
        ]
    }

    fn new(batch: Batch) -> Self {
        let row_total = batch.row_total;
        let FrameTotals {
            strips: strip_total,
            tiles: tile_total,
            fragments,
            uses_bins,
            ..
        } = batch.totals;
        let scratch = batch.stroke_scratch();
        let StrokeScratch {
            stroke_total,
            dash_total,
            dash_first,
            dash_blocks,
            dash_words_base,
            scan_words_base,
            staging_base,
            list_base,
            ..
        } = scratch;
        let active_tile_cap = batch.totals.active_tiles;
        let nodes_base =
            u32::try_from(batch.totals.stroke_end_words()).expect("nodes base fits u32");
        let tail_base = nodes_base + fragments * NODE_WORDS;
        let bin_base = tail_base;
        let active_tiles_base = tail_base;
        let complex_pix_base = active_tiles_base + active_tile_cap * ACTIVE_TILE_WORDS;

        let nonempty_base = row_total;
        let nonempty_words = tile_total.div_ceil(32);
        let tile_delta_base = nonempty_base + nonempty_words;
        let tile_head_base = tile_delta_base + tile_total * 4;
        let complex_area_base = tile_head_base + tile_total;

        let params: [u32; PARAMS_WORDS] = [
            batch.element_total,
            row_total,
            strip_total,
            u32::try_from(batch.end - batch.start).expect("coverage capacity fits u32"),
            tile_total,
            nonempty_base,
            tile_delta_base,
            tile_head_base,
            complex_area_base,
            nodes_base,
            bin_base,
            active_tiles_base,
            complex_pix_base,
            0,
            0,
            0,
            0,
            0,
            stroke_total,
            dash_total,
            dash_first,
            dash_blocks,
            0,
            dash_words_base,
            scan_words_base,
            staging_base,
            list_base,
            batch.seg_total,
        ];
        // `tile_delta`, `tile_head`, and `complex_area` self-clean to 0 via
        // `atomicExchange`, so only the header, `row_winding`, and
        // `tile_nonempty` bitset need clearing per batch.
        let work_clear_bytes = u64::from(WORK_HEADER_WORDS + tile_delta_base) * 4;
        Self {
            params,
            #[cfg(test)]
            sizes: Self::sizes(batch),
            work_clear_bytes,
            uses_bins,
        }
    }
}

/// Where the compute stroker's dashed scratch regions sit at the start of the
/// `coverage` buffer, in words: per-record words, scan blocks, fragment
/// staging and the compacted list (design section 8). Undashed strokes need
/// zero scratch because `stroke_emit` evaluates vertices directly.
#[derive(Clone, Copy, Debug)]
struct StrokeScratch {
    stroke_total: u32,
    dash_total: u32,
    /// Absolute index of the first dashed record; dashed records are the
    /// contiguous tail of the record order (7.4).
    dash_first: u32,
    dash_blocks: u32,
    dash_words_base: u32,
    scan_words_base: u32,
    staging_base: u32,
    list_base: u32,
}

impl Batch {
    const fn stroke_scratch(&self) -> StrokeScratch {
        let (stroke_total, dash_total) = (self.stroke_total, self.dash_total);
        let dash_blocks = dash_total.div_ceil(SCAN_BLOCK);
        let dash_words_base = 0;
        let scan_words_base = dash_words_base + dash_total * DASH_RECORD_WORDS;
        let staging_base = scan_words_base + dash_blocks * SCAN_BLOCK_WORDS;
        let list_base = staging_base + self.stage_total * STAGE_WORDS;
        StrokeScratch {
            stroke_total,
            dash_total,
            dash_first: stroke_total - dash_total,
            dash_blocks,
            dash_words_base,
            scan_words_base,
            staging_base,
            list_base,
        }
    }
}

/// The device's coverage buffer limits. Every buffer the coverage
/// kernels bind, the retained arena and the generation scratch alike,
/// must fit the binding limit,
/// `max_storage_buffer_binding_size.min(max_buffer_size)`. The scratch
/// buffers are retained across the frames that generate coverage
/// ([`GpuCoverage::submitted`]), so their size is no per-frame
/// allocation (water-rs/waterui#4174).
#[derive(Clone, Copy, Debug)]
pub struct CoverageLimit {
    /// The binding limit.
    bytes: u64,
}

impl CoverageLimit {
    pub fn new(limits: &wgpu::Limits) -> Self {
        Self {
            bytes: limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size),
        }
    }

    pub(crate) const fn words(self) -> u64 {
        self.bytes / 4
    }

    /// Divides the binding limit evenly across `surfaces` concurrently lowered
    /// surfaces so their combined automatic GPU coverage stays within the
    /// device arena cap (water-rs/waterui#5450).
    #[cold]
    #[inline(never)]
    pub(crate) fn with_surface_share(self, surfaces: usize) -> Self {
        let count = u64::try_from(surfaces.max(1)).expect("surface count fits u64");
        Self {
            bytes: (self.words() / count) * 4,
        }
    }

    /// The capacity term of the automatic route's predicate (decisions R1
    /// and R2, as water-rs/waterui#2544 amended them): whether the rows the
    /// single draw of `path`, placed at `bound`, would add to an otherwise
    /// empty batch each fit the binding limit and, with the batch's fixed
    /// bytes, the per-batch cap. Its inputs are the path's content, scale
    /// and placement, the surface size and the device limit, so it is as
    /// deterministic as the rest of the predicate. A path it refuses takes
    /// the CPU sweep. The rows are the whole path's, from the same
    /// [`path_rows`] [`GpuCoverage::draw`] sizes from. A path the
    /// route does not admit but that is forced onto the GPU is generated
    /// in row slices that each fit (water-rs/waterui#4108).
    pub fn admits(self, path: &GpuPath, bound: &GpuBound) -> bool {
        path_rows(path, &path.inputs(), bound, FrameTotals::default()).is_ok_and(|(rows, _)| {
            rows.largest() <= self.bytes && rows.total() + FRAME_FIXED_BYTES <= GPU_COV_MAX_BYTES
        })
    }
}

/// The running totals of a batch's misses that determine the peak sizes of
/// `buffers.coverage` and `buffers.work`.
#[derive(Clone, Copy, Default)]
struct FrameTotals {
    fragments: u32,
    strips: u32,
    tiles: u32,
    active_tiles: u32,
    bins: u32,
    dash_total: u32,
    stage_total: u32,
    list_total: u32,
    uses_bins: bool,
}

impl FrameTotals {
    #[inline]
    const fn stroke_end_words(self) -> u64 {
        if self.dash_total == 0 {
            return 0;
        }
        let dash_blocks = self.dash_total.div_ceil(SCAN_BLOCK) as u64;
        self.dash_total as u64 * DASH_RECORD_WORDS as u64
            + dash_blocks * SCAN_BLOCK_WORDS as u64
            + self.stage_total as u64 * STAGE_WORDS as u64
            + self.list_total as u64 * LIST_WORDS as u64
    }

    /// Total `buffers.coverage` words: dashed scratch (if any) + linked-list
    /// fragment nodes (`6 * fragments`) + tail shared by strip bins (`3 * bins`)
    /// and post-fragment buffers (`active_tiles`, `complex_pix`). Monotone in
    /// every field.
    #[inline]
    const fn coverage_words(self) -> u64 {
        let active_tile_cap = self.active_tiles as u64;
        let cx_pix_cap = self.fragments as u64 / 3;
        let bin_words = if self.uses_bins {
            self.bins as u64 * 3
        } else {
            0
        };
        let post_bin =
            active_tile_cap * ACTIVE_TILE_WORDS as u64 + cx_pix_cap * COMPLEX_PIX_WORDS as u64;
        let tail = if bin_words > post_bin {
            bin_words
        } else {
            post_bin
        };
        self.stroke_end_words() + self.fragments as u64 * NODE_WORDS as u64 + tail
    }
}

/// The aligned coverage-arena bytes one path at `bound` allocates.
#[inline]
pub fn block_bytes(bound: &GpuBound) -> u64 {
    let to64 = |n: usize| u64::try_from(n).expect("bound fits u64");
    let arena_words = (u64::from(BLOCK_HEADER_WORDS)
        + to64(bound.instance_cap) * u64::from(GEOMETRY_WORDS)
        + to64(bound.texels.div_ceil(4)))
    .next_multiple_of(u64::from(GEOMETRY_WORDS));
    arena_words * 4
}

/// The rows the draw of `path` at `bound`, reading `inputs` of it, adds
/// to decision R2's bound of a frame whose earlier misses reached
/// `before`, by buffer, and the totals after it. [`GpuCoverage::draw`]
/// and [`CoverageLimit::admits`] both size a path from here, so the route
/// predicate and the frame's check cannot disagree on what one path
/// costs; a row slice reads its own inputs, whose segments are
/// `bound.segments`.
fn path_rows(
    path: &GpuPath,
    inputs: &InputCounts,
    bound: &GpuBound,
    before: FrameTotals,
) -> Result<(BufferBounds, FrameTotals), RenderError> {
    if bound.grid_w > MAX_TOKEN_WIDTH || bound.grid_h > MAX_TOKEN_HEIGHT {
        return Err(RenderError::Unsupported(
            "GPU coverage dimensions exceed token range",
        ));
    }
    let key_range = || RenderError::Unsupported("GPU coverage key range exceeds u32");
    if bound.segments >= MAX_BATCH_SEGMENTS as usize {
        return Err(key_range());
    }
    let rows = bound.grid_h;
    let strips = bound.grid_h.div_ceil(crate::render::path::STRIP_H);
    let to64 = |n: usize| u64::try_from(n).expect("bound fits u64");
    let tiles = strips * bound.grid_w.div_ceil(TILE_W as usize);
    let (dash_records, stage, list) = if path.dash.is_some() {
        (
            u32::try_from(inputs.records).map_err(|_| key_range())?,
            u32::try_from(inputs.stage).map_err(|_| key_range())?,
            u32::try_from(inputs.dash_fragments()).map_err(|_| key_range())?,
        )
    } else {
        (0, 0, 0)
    };
    let path_uses_bins =
        path.dash.is_some() || bound.bins > bound.segments.saturating_mul(DIRECT_BIN_RATIO);
    let after = FrameTotals {
        fragments: u32::try_from(bound.fragments)
            .ok()
            .and_then(|fragments| before.fragments.checked_add(fragments))
            .filter(|&fragments| fragments <= u32::MAX / 16)
            .ok_or(RenderError::Unsupported(
                "GPU coverage fragment bound exceeds u32 addressing",
            ))?,
        strips: before.strips + u32::try_from(strips).map_err(|_| key_range())?,
        tiles: before.tiles + u32::try_from(tiles).map_err(|_| key_range())?,
        active_tiles: before.active_tiles
            + u32::try_from(tiles.min(bound.fragments).min(bound.active_tiles))
                .map_err(|_| key_range())?,
        bins: u32::try_from(bound.bins)
            .ok()
            .and_then(|bins| before.bins.checked_add(bins))
            .ok_or_else(key_range)?,
        dash_total: before
            .dash_total
            .checked_add(dash_records)
            .ok_or_else(key_range)?,
        stage_total: before
            .stage_total
            .checked_add(stage)
            .ok_or_else(key_range)?,
        list_total: before.list_total.checked_add(list).ok_or_else(key_range)?,
        uses_bins: before.uses_bins || path_uses_bins,
    };
    let arena = block_bytes(bound);
    let before_words = before.coverage_words();
    let work_words = to64(rows)
        + u64::from(after.tiles.div_ceil(32) - before.tiles.div_ceil(32))
        + to64(tiles) * 5
        + u64::from(after.fragments / 3 - before.fragments / 3);
    let mut bounds = BufferBounds {
        elements: to64(inputs.elements) * (std::mem::size_of::<GpuElement>() as u64),
        segments: to64(bound.segments) * 16,
        scratch: (after.coverage_words() - before_words) * 4,
        work: work_words * 4,
        paths: (PATH_WORDS as u64) * 4,
        arena,
        unbound: u64::from(ARGS_WORDS) * 4,
        ..BufferBounds::default()
    };
    bounds.add(&stroke_bounds(inputs, path.dash.as_deref()));
    Ok((bounds, after))
}

/// The bytes the stroke records of `inputs` add to the `strokes` buffer
/// (design section 8): the records and, for a dashed path, its
/// cumulative-length table. Scratch in `buffers.coverage` is accounted by
/// [`FrameTotals::coverage_words`].
fn stroke_bounds(inputs: &InputCounts, dash: Option<&DashTable>) -> BufferBounds {
    let to64 = |n: usize| u64::try_from(n).expect("bound fits u64");
    let mut bounds = BufferBounds {
        strokes: to64(inputs.records) * std::mem::size_of::<GpuStrokeRecord>() as u64,
        ..BufferBounds::default()
    };
    if let Some(dash) = dash {
        bounds.strokes += to64(dash.cum.len()) * 8;
    }
    bounds
}

fn allocation_sizes(mut sizes: [u64; 7]) -> [u64; 7] {
    sizes[0] = sizes[0].max(16);
    sizes[1] = sizes[1].max(48);
    sizes[2] = sizes[2].next_multiple_of(16).max(16);
    sizes[4] = sizes[4].max(16);
    sizes[6] = sizes[6].max(u64::from(WORK_HEADER_WORDS) * 4);
    sizes
}

/// The bounce buffer size an in-place compaction moving `copies` needs:
/// its moved bytes, at most one [`BOUNCE_BYTES`] phase.
fn bounce_size(copies: &[(u64, u64, u64)]) -> u64 {
    copies
        .iter()
        .map(|&(.., len)| len)
        .sum::<u64>()
        .min(BOUNCE_BYTES)
}

/// Record an in-place compaction's copies, `(src, dst, len)` byte
/// ranges of `arena`, through the `staging` bounce buffer `ensure`
/// sized, since a copy cannot read and write one buffer. A repack keeps
/// block order, so every destination lies at or below its source:
/// moving the blocks in ascending order, one bounce-sized phase at a
/// time, never overwrites content a later phase still reads
/// (water-rs/waterui#4108).
fn record_in_place(
    encoder: &mut wgpu::CommandEncoder,
    arena: &wgpu::Buffer,
    copies: &[(u64, u64, u64)],
    staging: &wgpu::Buffer,
) {
    let mut ascending = copies.to_vec();
    ascending.sort_unstable_by_key(|&(src, ..)| src);
    // Neighbouring blocks that shift by the same distance move as one run.
    let mut runs: Vec<(u64, u64, u64)> = Vec::with_capacity(ascending.len());
    for (src, dst, len) in ascending {
        assert!(
            dst < src,
            "an in-place repack moves blocks toward the front"
        );
        match runs.last_mut() {
            Some(run) if run.0 + run.2 == src && run.1 + run.2 == dst => run.2 += len,
            _ => runs.push((src, dst, len)),
        }
    }
    let capacity = staging.size();
    // The current phase's `(dst, bounce offset, len)` write-backs, recorded
    // once every read of the phase is.
    let mut phase: Vec<(u64, u64, u64)> = Vec::new();
    let write_back = |encoder: &mut wgpu::CommandEncoder, phase: &mut Vec<(u64, u64, u64)>| {
        for &(dst, offset, len) in phase.iter() {
            encoder.copy_buffer_to_buffer(staging, offset, arena, dst, len);
        }
        phase.clear();
    };
    let mut used = 0;
    for (mut src, mut dst, mut len) in runs {
        while len > 0 {
            let take = len.min(capacity - used);
            encoder.copy_buffer_to_buffer(arena, src, staging, used, take);
            phase.push((dst, used, take));
            used += take;
            src += take;
            dst += take;
            len -= take;
            if used == capacity {
                write_back(encoder, &mut phase);
                used = 0;
            }
        }
    }
    write_back(encoder, &mut phase);
}

/// A retained generation scratch buffer of at least `size` bytes: the
/// `previous` one while it is large enough, otherwise a new one that grows
/// at least twofold over it, within `limit`, so a working set creeping up
/// frame by frame reallocates a logarithmic number of times rather than
/// once per frame (water-rs/waterui#4174).
#[cfg(target_vendor = "apple")]
fn grown_metal_buffer(
    device: &wgpu::Device,
    previous: Option<&wgpu::Buffer>,
    previous_mtl: Option<&RawMtlBuffer>,
    label: &'static str,
    (size, limit): (u64, u64),
    usage: wgpu::BufferUsages,
) -> (wgpu::Buffer, Option<RawMtlBuffer>) {
    let grown = grown_size(previous.map(wgpu::Buffer::size), size, limit);
    let keep = previous.is_some_and(|b| b.size() == grown);
    sized_metal_buffer(
        device,
        previous.filter(|_| keep),
        previous_mtl.filter(|_| keep),
        label,
        grown,
        usage,
    )
}

#[cfg(target_vendor = "apple")]
fn sized_metal_buffer(
    device: &wgpu::Device,
    previous: Option<&wgpu::Buffer>,
    previous_mtl: Option<&RawMtlBuffer>,
    label: &'static str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> (wgpu::Buffer, Option<RawMtlBuffer>) {
    if let (Some(buffer), Some(mtl)) = (previous.filter(|b| b.size() >= size), previous_mtl) {
        return (buffer.clone(), Some(mtl.clone()));
    }
    create_metal_private_buffer(device, label, size, usage)
}

#[cfg(not(target_vendor = "apple"))]
fn grown_buffer(
    device: &wgpu::Device,
    previous: Option<&wgpu::Buffer>,
    label: &'static str,
    (size, limit): (u64, u64),
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    let grown = grown_size(previous.map(wgpu::Buffer::size), size, limit);
    sized_buffer(
        device,
        previous.filter(|buffer| buffer.size() == grown),
        label,
        grown,
        usage,
    )
}

/// Above this threshold, generation scratch buffers grow by 1.125× rather
/// than doubling, so a small increase in a large path's fragment or tile bound
/// does not reserve megabytes of slack.
const SCRATCH_GENTLE_GROWTH_BYTES: u64 = 512 << 10;

/// The size of the scratch buffer [`grown_buffer`] holds for `size` bytes
/// over a `previous` buffer of that size: the previous one while it is
/// large enough, otherwise grown within `limit` and at least `size`.
/// Admission ([`GpuCoverage::planned_bytes`]) plans with the same rule.
fn grown_size(previous: Option<u64>, size: u64, limit: u64) -> u64 {
    match previous {
        Some(previous) if previous >= size => previous,
        Some(previous) => {
            let target = if previous >= SCRATCH_GENTLE_GROWTH_BYTES {
                (previous + previous / 8).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            } else {
                previous * 2
            };
            target.min(limit).max(size)
        }
        None => size,
    }
}

/// The generation scratch bytes held for the per-buffer `sizes` (already
/// through [`allocation_sizes`]) over the `resident` buffers' sizes, in
/// the same order: each grown by [`grown_size`], plus the parameter
/// blocks. `sizes[5]`, the dispatch arguments, is fixed, so it never grows.
fn scratch_bytes(sizes: [u64; 7], resident: Option<[u64; 7]>, limit: u64) -> u64 {
    sizes
        .into_iter()
        .enumerate()
        .map(|(index, size)| grown_size(resident.map(|r| r[index]), size, limit))
        .sum::<u64>()
        + PARAMS_BLOCKS * u64::from(PARAMS_STRIDE)
}

#[cfg(not(target_vendor = "apple"))]
fn sized_buffer(
    device: &wgpu::Device,
    previous: Option<&wgpu::Buffer>,
    label: &'static str,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    if let Some(buffer) = previous.filter(|buffer| buffer.size() >= size) {
        return buffer.clone();
    }
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::stroke_abi::{CLOSE, FRAG_START_CAP};
    use kurbo::{Affine, PathEl, Point};

    /// A coverage frame on `device` with an undrawn budget that never
    /// evicts.
    fn uncapped(device: &wgpu::Device) -> GpuCoverage {
        GpuCoverage::new(
            device,
            None,
            u64::MAX,
            super::super::PipelineCache::default(),
        )
    }

    #[test]
    fn coverage_pipelines_follow_later_stroke_and_dash_use() {
        let Some((device, _, delivery)) = delivery_device() else {
            return;
        };
        let mut coverage = uncapped(&device);
        let mut batch = Batch {
            element_total: 1,
            ..Batch::default()
        };
        coverage.ensure_pipes(&device, delivery, batch, false);
        let pipes = coverage.pipes.as_ref().unwrap();
        let fill = pipes.flatten.clone();
        assert!(fill.is_some());
        assert!(pipes.strokes.is_none());
        assert!(pipes.dashes.is_none());

        batch.stroke_total = 1;
        coverage.ensure_pipes(&device, delivery, batch, false);
        let pipes = coverage.pipes.as_ref().unwrap();
        let stroke = pipes.strokes.as_ref().unwrap().stroke_emit.clone();
        assert_eq!(pipes.flatten, fill);
        assert!(pipes.dashes.is_none());

        batch.dash_total = 1;
        coverage.ensure_pipes(&device, delivery, batch, true);
        let pipes = coverage.pipes.as_ref().unwrap();
        assert_eq!(pipes.flatten, fill);
        assert_eq!(pipes.strokes.as_ref().unwrap().stroke_emit, stroke);
        assert!(pipes.bins.is_some());
        assert!(pipes.dashes.is_some());
    }

    /// Both road layers of `road-network-batches` scaled to `2752×2064`
    /// (iPad Pro M4 / 4K-class native resolution) fit comfortably inside the
    /// default 128 MiB storage binding limit and the 256 MiB batch cap, so
    /// the automatic route admits them on GPU instead of falling back to CPU
    /// sweep.
    #[test]
    fn road_layers_admit_at_2752x2064() {
        let scene = cherenkov_scene::Scene::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scenes/perf/road-network-batches"),
        )
        .expect("generated road scene");
        let cherenkov_scene::Item::Layer(layer) = &scene.root.items[0] else {
            panic!("road layer")
        };
        let scale = 2752.0 / 1024.0;
        let raster = Affine::scale(scale);
        let tol = crate::render::path::FLATTEN / scale;
        let limit = CoverageLimit::new(&wgpu::Limits::default());
        for (index, item) in layer.items.iter().enumerate() {
            let cherenkov_scene::Item::Draw(cherenkov_scene::Draw::Stroke {
                shape, stroke, ..
            }) = item
            else {
                panic!("road stroke")
            };
            let shape = cherenkov::ShapeData::Path {
                elements: shape.to_path().elements().into(),
                rule: cherenkov::FillRule::NonZero,
            };
            let path = crate::render::path::stroke::prepare(
                &shape,
                &stroke.into(),
                raster,
                tol,
                (2752.0, 2064.0),
            )
            .expect("road encodes");
            let (rows, _) = path_rows(&path, &path.inputs(), &path.bound, FrameTotals::default())
                .expect("road rows");
            tracing::debug!(
                road = index,
                scratch = rows.scratch,
                largest = rows.largest(),
                total = rows.total(),
                segments = path.bound.segments,
                bins = path.bound.bins,
                fragments = path.bound.fragments,
                "road layer @ 2752x2064"
            );
            assert!(
                limit.admits(&path, &path.bound),
                "road {index} at 2752x2064 should admit under default 128 MiB limit (largest={}, total={})",
                rows.largest(),
                rows.total()
            );
        }
    }

    #[test]
    fn dense_path_scratch_bound_covers_radix_sort() {
        let Some(device) = device() else {
            return;
        };
        let mut elements = Vec::new();
        for _ in 0..256 {
            elements.extend([
                PathEl::MoveTo(Point::new(0.0, 0.0)),
                PathEl::LineTo(Point::new(64.0, 64.0)),
                PathEl::LineTo(Point::new(0.0, 64.0)),
                PathEl::ClosePath,
            ]);
        }
        let path = crate::render::path::prepare_gpu(&elements, Affine::IDENTITY, (64.0, 64.0));
        let mut frame = uncapped(&device);
        frame.begin_frame(Instant::now());
        frame
            .draw(&GpuDraw::new(1, 0, Affine::IDENTITY, path, (64, 64)), true)
            .expect("dense path fits");
        let plan = BatchPlan::new(frame.batch);
        assert!(
            plan.sizes[0] <= frame.batch.bound.scratch,
            "allocation {} exceeds admitted scratch {}",
            plan.sizes[0],
            frame.batch.bound.scratch
        );
    }

    #[test]
    fn sparse_capacity_tracks_perimeter_and_rejects_over_budget() {
        fn rectangle(size: u32) -> crate::render::path::GpuPath {
            let edge = f64::from(size);
            crate::render::path::prepare_gpu(
                &[
                    PathEl::MoveTo(Point::new(0.0, 0.0)),
                    PathEl::LineTo(Point::new(edge, 0.0)),
                    PathEl::LineTo(Point::new(edge, edge)),
                    PathEl::LineTo(Point::new(0.0, edge)),
                    PathEl::ClosePath,
                ],
                Affine::IDENTITY,
                (edge, edge),
            )
        }
        let small = rectangle(1024).bound;
        let large_path = rectangle(4096);
        let large = large_path.bound;
        assert!(large.fragments <= 4 * small.fragments);
        assert!(large.texels <= 4 * small.texels);
        assert!(large.cell_cap <= 4 * small.cell_cap);
        let Some(device) = device() else {
            return;
        };
        let mut frame = uncapped(&device);
        frame.begin_frame(Instant::now());
        frame
            .draw(
                &GpuDraw::new(1, 0, Affine::IDENTITY, large_path, (4096, 4096)),
                true,
            )
            .expect("sparse 4096-square capacity");
        assert!(frame.batch.bound.total() < GPU_COV_MAX_BYTES);
        let huge_path = rectangle(1_000_000);
        let before = frame.paths.len();
        assert!(
            frame
                .draw(
                    &GpuDraw::new(2, 0, Affine::IDENTITY, huge_path, (1_000_000, 1_000_000),),
                    true
                )
                .is_err()
        );
        assert_eq!(frame.paths.len(), before, "reject before appending a path");
    }

    #[test]
    fn compact_evicts_undrawn_entries_to_fit_device_limit() {
        let path = crate::render::path::prepare_gpu(
            &[
                PathEl::MoveTo(Point::new(0.0, 0.0)),
                PathEl::LineTo(Point::new(256.0, 0.0)),
                PathEl::LineTo(Point::new(256.0, 256.0)),
                PathEl::LineTo(Point::new(0.0, 256.0)),
                PathEl::ClosePath,
            ],
            Affine::IDENTITY,
            (256.0, 256.0),
        );
        let one_block = block_bytes(&path.bound);
        let limit_bytes = one_block * 2 + one_block / 2;
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: limit_bytes,
            max_buffer_size: limit_bytes,
            ..wgpu::Limits::default()
        };
        // Large undrawn budget so `evict_undrawn()` does not evict entries from
        // frame 1 on its own; `compact()` must evict them to stay within the
        // device binding limit.
        let mut cov = GpuCoverage::with_limits(&limits, None, limit_bytes * 4);
        cov.begin_frame(Instant::now());
        cov.settle(true);
        cov.draw(
            &GpuDraw::new(1, 0, Affine::IDENTITY, path.clone(), (256, 256)),
            true,
        )
        .expect("first entry fits");
        cov.draw(
            &GpuDraw::new(2, 0, Affine::IDENTITY, path.clone(), (256, 256)),
            true,
        )
        .expect("second entry fits");

        // Frame 2 draws two new entries that fit the device limit on their own
        // once the two undrawn entries from frame 1 are evicted.
        cov.begin_frame(Instant::now());
        cov.settle(true);
        cov.draw(
            &GpuDraw::new(3, 0, Affine::IDENTITY, path.clone(), (256, 256)),
            true,
        )
        .expect("third entry evicts oldest undrawn entry");
        cov.draw(
            &GpuDraw::new(4, 0, Affine::IDENTITY, path, (256, 256)),
            true,
        )
        .expect("fourth entry evicts remaining undrawn entry");
        assert!(cov.validate_output_sizes(&limits).is_ok());
        assert_eq!(cov.entries.len(), 2);
    }

    #[test]
    fn draw_refuses_a_bound_over_the_device_binding_limit() {
        let rectangle = |size: u32| {
            let edge = f64::from(size);
            crate::render::path::prepare_gpu(
                &[
                    PathEl::MoveTo(Point::new(0.0, 0.0)),
                    PathEl::LineTo(Point::new(edge, 0.0)),
                    PathEl::LineTo(Point::new(edge, edge)),
                    PathEl::LineTo(Point::new(0.0, edge)),
                    PathEl::ClosePath,
                ],
                Affine::IDENTITY,
                (edge, edge),
            )
        };
        let Some(device) = device() else {
            return;
        };
        let mut probe = uncapped(&device);
        probe.begin_frame(Instant::now());
        probe
            .draw(
                &GpuDraw::new(1, 0, Affine::IDENTITY, rectangle(4096), (4096, 4096)),
                true,
            )
            .expect("fits the device's own limits");
        // A device whose binding limit sits below the combined arena block
        // bound of this draw (which row-slicing cannot shrink), far under the
        // 256 MiB cap.
        let small = wgpu::Limits {
            max_storage_buffer_binding_size: probe.batch.bound.arena / 2,
            ..wgpu::Limits::default()
        };
        let mut frame = GpuCoverage::with_limits(&small, None, u64::MAX);
        frame.begin_frame(Instant::now());
        assert!(
            frame
                .draw(
                    &GpuDraw::new(1, 0, Affine::IDENTITY, rectangle(4096), (4096, 4096),),
                    true
                )
                .is_err(),
            "draw must refuse what record_prologue would reject"
        );
        assert_eq!(frame.paths.len(), 0, "reject before appending a path");
        // A limit above every single buffer's bound but below their sum:
        // the frame fits each binding, so it is accepted.
        assert!(probe.batch.bound.largest() < probe.batch.bound.total());
        let between = wgpu::Limits {
            max_storage_buffer_binding_size: probe.batch.bound.largest(),
            ..wgpu::Limits::default()
        };
        let mut frame = GpuCoverage::with_limits(&between, None, u64::MAX);
        frame.begin_frame(Instant::now());
        frame
            .draw(
                &GpuDraw::new(1, 0, Affine::IDENTITY, rectangle(4096), (4096, 4096)),
                true,
            )
            .expect("every buffer fits the binding limit");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario: both roads' frame, its batches, the replay read back and the commit lifecycle"
    )]
    fn road_paths_share_bounded_scratch() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let draws: Vec<_> = road_paths()
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                GpuDraw::new(index as u64 + 1, 0, Affine::IDENTITY, path, (1024, 768))
            })
            .collect();
        let [first, second] = &draws[..] else {
            panic!("two road layers")
        };
        let mut frame = uncapped(&device);
        let output_bytes: u64 = draws
            .iter()
            .map(|draw| {
                assert!(frame.limit.admits(&draw.path, &draw.path.bound));
                path_rows(
                    &draw.path,
                    &draw.path.inputs(),
                    &draw.path.bound,
                    FrameTotals::default(),
                )
                .expect("path rows")
                .0
                .arena
            })
            .sum();
        assert!(
            output_bytes + 64 < frame.limit.bytes,
            "both retained outputs fit"
        );
        let max_single_scratch = draws
            .iter()
            .map(|draw| {
                path_rows(
                    &draw.path,
                    &draw.path.inputs(),
                    &draw.path.bound,
                    FrameTotals::default(),
                )
                .expect("path rows")
                .0
                .largest()
            })
            .max()
            .expect("two road layers");
        // Compacted scratch fits both roads in one batch at default device
        // limits; tighten the binding limit just above the larger single road
        // so this test still exercises multi-batch scratch sharing.
        frame.limit.bytes = max_single_scratch + 1024;
        frame.begin_frame(Instant::now());
        frame.draw(first, false).expect("first road fits");
        frame
            .draw(second, true)
            .expect("individually admitted roads share bounded scratch");
        assert_eq!(frame.batches.len(), 1, "two dispatch batches");
        frame.begin_frame(Instant::now());
        frame
            .draw(first, false)
            .expect("first road after abandoned commit");
        frame
            .draw(second, true)
            .expect("second road after abandoned commit");
        assert_eq!(frame.generated(), 2, "unsubmitted results are regenerated");
        assert!(
            frame.arena().is_none(),
            "planning allocates no intermediate arenas"
        );
        let planned_bytes = frame.planned_bytes();
        frame.ensure(&device).expect("coverage buffers fit");
        assert_eq!(
            frame.bytes(),
            planned_bytes,
            "admission budgets actual buffer allocations"
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        frame.record_prologue(&device, &queue, &mut encoder, delivery, None);
        let arena = frame.arena().expect("retained arena");
        let first_entry = &frame.entries[&first.key];
        let second_entry = &frame.entries[&second.key];
        let copies = [
            (arena, u64::from(first_entry.base) * 4, 4),
            (arena, u64::from(second_entry.base) * 4, 4),
            (frame.draws_buffer(), 0, u64::from(ARGS_WORDS) * 8),
        ];
        let words = read_back(&device, &queue, &copies, encoder);
        for (index, entry) in [first_entry, second_entry].into_iter().enumerate() {
            let count = words[index][0];
            assert!(
                count > 0 && count <= entry.geometry_slots,
                "batch writes its own output block"
            );
            for offset in [
                1,
                ARGS_PARTIAL as usize / 4 + 1,
                ARGS_NORMAL as usize / 4 + 1,
            ] {
                assert_eq!(words[2][index * ARGS_WORDS as usize + offset], count);
            }
        }
        let generation_bytes = frame.generation_resident_bytes();
        assert!(generation_bytes > 0);
        assert_eq!(
            frame.generation_reservation(),
            0,
            "resident scratch is already counted"
        );
        frame.submitted();
        assert!(
            frame.buffers.is_some(),
            "a generating frame retains its scratch"
        );
        assert_eq!(
            frame.generation_reservation(),
            0,
            "retained scratch is not reserved twice"
        );
        assert_eq!(frame.uploads.len(), 0);
        frame.begin_frame(Instant::now());
        frame.draw(first, false).expect("first cache hit");
        frame.draw(second, true).expect("second cache hit");
        assert!(!frame.has_misses(), "both batches remain cached");
        let arena_generation = frame.arena_generation();
        let resident = frame.bytes();
        frame.compact(0).expect("first planned repack");
        frame.compact(0).expect("second planned repack");
        assert_eq!(frame.arena_generation(), arena_generation);
        assert_eq!(frame.bytes(), resident, "copy source is counted once");
        frame.ensure(&device).expect("coverage buffers fit");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        frame.record_prologue(&device, &queue, &mut encoder, delivery, None);
        let replay = read_back(
            &device,
            &queue,
            &[(frame.draws_buffer(), 0, u64::from(ARGS_WORDS) * 8)],
            encoder,
        );
        assert_eq!(replay[0], words[2], "cached coverage preserves draw counts");
        frame.submitted();
        assert!(
            frame.buffers.is_some(),
            "a frame that generates nothing leaves release to the idle interval"
        );
        let interval = Duration::from_secs(1);
        frame.release_idle(Instant::now() + interval, interval);
        assert!(frame.buffers.is_none(), "idle scratch is released");
        assert_eq!(
            frame.generation_reservation(),
            generation_bytes,
            "released scratch stays reserved for the next generation"
        );
        frame.finish_pictures();
        assert!(!frame.entries.contains_key(&first.key));
        frame.begin_frame(Instant::now());
        frame
            .draw(second, false)
            .expect("ordinary entry shared with a picture");
        assert!(!frame.has_misses());
        frame.settle(true);
        frame.ensure(&device).expect("ordinary coverage fits");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        frame.record_prologue(&device, &queue, &mut encoder, delivery, None);
        let survivor = &frame.entries[&second.key];
        let surviving = read_back(
            &device,
            &queue,
            &[(
                frame.arena().expect("ordinary arena"),
                u64::from(survivor.base) * 4,
                4,
            )],
            encoder,
        );
        assert_eq!(
            surviving[0], words[1],
            "ordinary coverage survives retirement"
        );
        frame.submitted();
        frame.finish_pictures();
        assert!(
            frame.entries.contains_key(&second.key),
            "ordinary sharing remains retained"
        );
        frame.trim();
        assert_eq!(frame.generation_reservation(), 0);
    }

    /// Uploads stage within the chunk bound — the allocator's
    /// suballocation block under the binding limit — a write larger than
    /// the room left continuing in the next chunk (water-rs/waterui#4174).
    #[test]
    fn upload_chunks_stay_within_the_suballocation_block() {
        let Some((device, _, _)) = delivery_device() else {
            return;
        };
        let mut frame = uncapped(&device);
        frame.limit.bytes = 64;
        assert_eq!(frame.staging_chunk(), 64, "no block: the binding limit");
        frame.suballocation = Some(1024);
        assert_eq!(frame.staging_chunk(), 64, "never above the binding limit");
        frame.limit.bytes = 4096;
        assert_eq!(frame.staging_chunk(), 1024, "the block bounds a chunk");
        let chunk = frame.staging_chunk();
        let target = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("upload target"),
            size: 4096,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut upload = BatchUpload::new(chunk);
        for size in [600, 600, 300, 3000, 100] {
            upload.write_buffer(&target, 0, &vec![0; size]);
        }
        let sizes: Vec<_> = upload.chunks.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1024, 1024, 1024, 1024, 504]);
        let staged: u64 = upload.copies.iter().map(|copy| copy.4).sum();
        assert_eq!(staged, 4600, "every byte is copied once");
    }

    /// The binding limit the sliced frames below run under: below the
    /// scratch of the largest road, above any one strip's.
    const SLICING_LIMIT: u64 = 16 << 20;

    /// A path whose scratch passes the binding limit is generated in row
    /// slices across batches whose every scratch buffer and upload
    /// staging chunk stays within it (water-rs/waterui#4108); the slices
    /// compose into the one entry the draw replays, and its coverage
    /// matches the unsliced coverage of a device whose limit holds the
    /// whole road.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one scenario: every bound the sliced frame holds, then its coverage against the unsliced frame"
    )]
    fn a_road_over_the_binding_limit_is_sliced_to_the_unsliced_coverage() {
        // The per-batch sizes below are the evidence for the slicing; they
        // must be visible on a plain `--no-capture` run.
        let _tracing = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_test_writer()
                .with_max_level(tracing::level_filters::LevelFilter::DEBUG)
                .finish(),
        );
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let block = SLICING_LIMIT;
        let paths = road_paths();
        let draws: Vec<_> = (0..2 * paths.len())
            .map(|index| {
                let path = paths[index % paths.len()].clone();
                GpuDraw::new(index as u64 + 1, 0, Affine::IDENTITY, path, (1024, 768))
            })
            .collect();
        let mut frame = uncapped(&device);
        for draw in &draws {
            assert!(frame.limit.admits(&draw.path, &draw.path.bound));
        }
        assert!(
            paths.iter().any(|path| {
                path_rows(path, &path.inputs(), &path.bound, FrameTotals::default())
                    .expect("road rows")
                    .0
                    .largest_scratch()
                    > block
            }),
            "a road's scratch outgrows the limit"
        );
        frame.limit.bytes = block;
        frame.begin_frame(Instant::now());
        for draw in &draws {
            frame.draw(draw, true).expect("road slices fit the limit");
        }
        let slices: Vec<u32> = draws
            .iter()
            .map(|draw| frame.entries[&draw.key].slices)
            .collect();
        assert!(slices.iter().any(|&n| n > 1), "a road is sliced");
        for (index, &n) in slices.iter().enumerate() {
            assert_eq!(n, slices[index % paths.len()], "same road, same slices");
        }
        for batch in frame.batches.iter().chain([&frame.batch]) {
            let bound = batch.bound;
            assert!(bound.largest_scratch() <= block, "bound within limit");
            tracing::debug!(
                records = batch.end - batch.start,
                elements = bound.elements,
                segments = bound.segments,
                scratch = bound.scratch,
                strokes = bound.strokes,
                work = bound.work,
                arena = bound.arena,
                "sliced batch"
            );
        }
        tracing::debug!(
            ?slices,
            batches = frame.batches.len() + 1,
            block,
            "road slices"
        );
        for draw in &draws[..paths.len()] {
            for slice in frame
                .slices(&draw.path, draw.raster, draw.clip)
                .expect("road slices")
            {
                assert_slice_fits_its_bound(draw, &slice, (&device, &queue, delivery));
            }
        }
        let (in_slices, staged) =
            coverage_blocks(&mut frame, (&device, &queue, delivery), &draws, block);
        // Each slice stages only the inputs reaching its rows, so the frame
        // stages every road's inputs about once — a subpath across a slice
        // boundary once per slice it reaches — beside each batch's own
        // parameters, path records, work items and dash tables, never
        // once per slice (water-rs/waterui#4131).
        let inputs: u64 = draws
            .iter()
            .map(|draw| {
                let path = &draw.path;
                (path.elements.len() * std::mem::size_of::<GpuElement>()
                    + path.strokes.len() * std::mem::size_of::<GpuStrokeRecord>()
                    + path.dash.as_deref().map_or(0, |dash| dash.cum.len() * 8))
                    as u64
            })
            .sum();
        let per_batch: u64 = frame
            .batches
            .iter()
            .chain([&frame.batch])
            .map(|&batch| {
                let BatchPlan { sizes, .. } = BatchPlan::new(batch);
                PARAMS_BLOCKS * u64::from(PARAMS_STRIDE)
                    + sizes[3]
                    + sizes[6]
                    + u64::from(batch.dash_table_words) * 4
            })
            .sum();
        tracing::debug!(staged, inputs, per_batch, "sliced frame upload");
        assert!(
            staged <= inputs + inputs / 4 + per_batch,
            "a sliced frame staged {staged} bytes for {inputs} bytes of inputs and \
             {per_batch} of per-batch data"
        );
        let mut whole = uncapped(&device);
        whole.begin_frame(Instant::now());
        for draw in &draws {
            whole.draw(draw, true).expect("road fits uncapped");
            assert_eq!(whole.entries[&draw.key].slices, 1, "uncapped is unsliced");
        }
        let (at_once, _) =
            coverage_blocks(&mut whole, (&device, &queue, delivery), &draws, u64::MAX);
        for (sliced, unsliced) in in_slices.iter().zip(&at_once) {
            cherenkov_oracle::metrics::assert_images_match(unsliced, sliced);
        }
    }

    /// A path one of whose strips alone passes the binding limit cannot
    /// be sliced under it, and no batch holds it whole either: the draw
    /// is refused before anything is appended. The limit here is one
    /// stroke record, less than any strip's path record alone.
    #[test]
    fn a_path_with_a_strip_over_the_binding_limit_is_refused() {
        let Some((device, _, _)) = delivery_device() else {
            return;
        };
        let mut frame = uncapped(&device);
        frame.limit.bytes = std::mem::size_of::<GpuStrokeRecord>() as u64;
        frame.begin_frame(Instant::now());
        for (index, path) in road_paths().into_iter().enumerate() {
            let draw = GpuDraw::new(index as u64 + 1, 0, Affine::IDENTITY, path, (1024, 768));
            assert!(frame.draw(&draw, true).is_err(), "an unfittable road");
        }
        assert_eq!(frame.paths.len(), 0, "refused before appending a path");
    }

    /// Handles to the retained scratch buffers, compared by identity.
    fn scratch(frame: &GpuCoverage) -> [wgpu::Buffer; 7] {
        let buffers = frame.buffers.as_ref().expect("scratch retained");
        [
            buffers.elements.clone(),
            buffers.paths.clone(),
            buffers.segments.clone(),
            buffers.coverage.as_ref().expect("coverage").clone(),
            buffers.strokes.clone(),
            buffers.args.clone(),
            buffers.work.as_ref().expect("work").clone(),
        ]
    }

    /// Admitted roads are never sliced: they run in the batches the
    /// binding limit and the per-batch cap alone require, where the
    /// allocator's block size once split them. The frame's scratch
    /// outlives its submit: a later generating frame
    /// of the same size reuses the very buffers, one that needs more
    /// replaces them, and they are released once no frame has needed
    /// them for the idle interval (water-rs/waterui#4174, #4193).
    #[test]
    fn generation_scratch_is_released_after_the_idle_interval() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let gpu = (&device, &queue, delivery);
        let draws: Vec<_> = road_paths()
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                GpuDraw::new(index as u64 + 1, 0, Affine::IDENTITY, path, (1024, 768))
            })
            .collect();
        let moved = |draw: &GpuDraw, content| {
            GpuDraw::new(content, 0, Affine::IDENTITY, draw.path.clone(), (1024, 768))
        };
        let mut frame = uncapped(&device);
        // The smaller road first, so the larger one outgrows its scratch.
        let size = |draw: &GpuDraw| {
            path_rows(
                &draw.path,
                &draw.path.inputs(),
                &draw.path.bound,
                FrameTotals::default(),
            )
            .expect("road rows")
            .0
            .total()
        };
        let (small, large) = if size(&draws[0]) < size(&draws[1]) {
            (&draws[0], &draws[1])
        } else {
            (&draws[1], &draws[0])
        };
        // The clock is injected: each frame starts a `step` after the last.
        let interval = Duration::from_secs(1);
        let step = Duration::from_millis(400);
        let start = Instant::now();
        let first = [moved(small, 10)];
        coverage_frame(&mut frame, gpu, &[&first[0]], start);
        let retained = scratch(&frame);
        let bytes = frame.bytes();
        assert_eq!(
            frame.idle_deadline(interval),
            Some(start + interval),
            "the deadline is an idle interval after the generating frame"
        );
        // The same content at a shifted subpixel placement misses again,
        // superseding its prior arena block: nothing allocates.
        let second = [GpuDraw::new(
            10,
            0,
            Affine::translate((0.25, 0.0)),
            small.path.clone(),
            (1024, 768),
        )];
        coverage_frame(&mut frame, gpu, &[&second[0]], start + step);
        assert_eq!(scratch(&frame), retained, "an equal frame reuses scratch");
        assert_eq!(frame.bytes(), bytes, "and holds no more");
        assert_eq!(
            frame.idle_deadline(interval),
            Some(start + step + interval),
            "a generating frame defers the deadline"
        );
        // A frame needing more grows what it needs.
        let (a, b) = (moved(small, 12), moved(large, 13));
        coverage_frame(&mut frame, gpu, &[&a, &b], start + step * 2);
        assert!(frame.bytes() > bytes, "a larger frame grows scratch");
        let grown = scratch(&frame);
        assert_ne!(grown, retained, "a larger frame replaces what it outgrew");
        // A smaller frame afterwards keeps the larger buffers.
        coverage_frame(&mut frame, gpu, &[&moved(small, 14)], start + step * 3);
        assert_eq!(scratch(&frame), grown, "scratch never shrinks while used");
        let last = start + step * 3;
        // A frame that only replays neither releases nor defers.
        coverage_frame(&mut frame, gpu, &[&moved(small, 14)], last + step);
        assert_eq!(scratch(&frame), grown, "a replaying frame keeps scratch");
        assert_eq!(frame.idle_deadline(interval), Some(last + interval));
        // No frame follows: scratch survives until the interval elapses.
        assert!(!frame.release_idle(last + Duration::from_millis(999), interval));
        assert_eq!(
            scratch(&frame),
            grown,
            "released only once the idle time is up"
        );
        assert!(frame.release_idle(last + interval, interval));
        assert!(frame.buffers.is_none(), "an idle interval releases scratch");
        assert_eq!(
            frame.idle_deadline(interval),
            None,
            "nothing is left to release"
        );
        assert_eq!(
            frame.bytes(),
            frame.arena().map_or(0, wgpu::Buffer::size)
                + frame.arena.bounce.as_ref().map_or(0, wgpu::Buffer::size)
                + frame.draws_buffer.as_ref().map_or(0, wgpu::Buffer::size),
            "only the arena and draw list remain"
        );
        let mut whole = uncapped(&device);
        whole.begin_frame(Instant::now());
        for draw in &draws {
            whole.draw(draw, true).expect("road fits");
            assert_eq!(whole.entries[&draw.key].slices, 1, "the road is whole");
        }
        assert!(
            whole.batches.len() < draws.len(),
            "roads share batches under the binding limit"
        );
    }

    /// `slice` of `draw`, generated alone, uses no more bins and
    /// fragments than the bound its rows were sized for.
    fn assert_slice_fits_its_bound(
        draw: &GpuDraw,
        slice: &Slice,
        (device, queue, delivery): (
            &wgpu::Device,
            &wgpu::Queue,
            crate::render::shaders::ShaderDelivery,
        ),
    ) {
        let mut probe = uncapped(device);
        probe.begin_frame(Instant::now());
        probe
            .generate(draw, std::slice::from_ref(slice), true)
            .expect("a slice draws alone");
        probe.ensure(device).expect("slice buffers fit");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        probe.record_prologue(device, queue, &mut encoder, delivery, None);
        let work = probe
            .buffers
            .as_ref()
            .expect("scratch sized")
            .work
            .as_ref()
            .expect("work sized")
            .clone();
        let used = read_back(device, queue, &[(&work, 0, 8)], encoder);
        let (bins, fragments) = (used[0][0] as usize, used[0][1] as usize);
        assert!(
            bins <= slice.bound.bins && fragments <= slice.bound.fragments,
            "slice rows {:?} used ({bins}, {fragments}) of ({}, {})",
            slice.clip,
            slice.bound.bins,
            slice.bound.fragments
        );
        probe.submitted();
    }

    /// Records `frame`'s prologue for `draws`, checks every generation
    /// buffer and upload staging chunk against `limit`, and returns each
    /// draw's coverage on its 1024 × 768 target, decoded from the block
    /// the draw replays the way the cell-buffer vertex and fragment
    /// stages read it, and the bytes the batches' ordered uploads staged.
    fn coverage_blocks(
        frame: &mut GpuCoverage,
        (device, queue, delivery): (
            &wgpu::Device,
            &wgpu::Queue,
            crate::render::shaders::ShaderDelivery,
        ),
        draws: &[GpuDraw],
        limit: u64,
    ) -> (Vec<cherenkov_oracle::image::F32Image>, u64) {
        frame.ensure(device).expect("coverage buffers fit");
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let timing = device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
            .then(|| {
                device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("coverage prologue timing"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                })
            });
        frame.record_prologue(
            device,
            queue,
            &mut encoder,
            delivery,
            timing
                .as_ref()
                .map(|query_set| wgpu::ComputePassTimestampWrites {
                    query_set,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
        );
        let buffers = frame.buffers.as_ref().expect("scratch sized");
        for buffer in [
            &buffers.params,
            &buffers.elements,
            &buffers.paths,
            &buffers.segments,
            buffers.coverage.as_ref().expect("coverage sized"),
            &buffers.strokes,
            &buffers.args,
            buffers.work.as_ref().expect("work sized"),
        ] {
            assert!(buffer.size() <= limit, "scratch is {} bytes", buffer.size());
        }
        for upload in &frame.uploads {
            assert!(
                upload.size() <= limit,
                "upload staging is {}",
                upload.size()
            );
        }
        let staged = frame.uploads.iter().map(wgpu::Buffer::size).sum();
        let arena = frame.arena().expect("retained arena");
        let copies: Vec<_> = draws
            .iter()
            .map(|draw| {
                let entry = &frame.entries[&draw.key];
                (arena, u64::from(entry.base) * 4, u64::from(entry.words) * 4)
            })
            .collect();
        let blocks = read_back(device, queue, &copies, encoder);
        let images = draws
            .iter()
            .zip(&blocks)
            .map(|(draw, block)| {
                let entry = &frame.entries[&draw.key];
                assert!(block[0] > 0, "the road emits");
                assert!(block[0] <= entry.geometry_slots, "within the block's slots");
                decode_block(
                    block,
                    entry.texel_base - entry.base,
                    entry.origin,
                    draw.shift,
                )
            })
            .collect();
        frame.submitted();
        assert!(frame.buffers.is_some(), "submit retains generation scratch");
        (images, staged)
    }

    /// The coverage one arena block holds — its count word, geometry
    /// records and packed R8 texels (`shared.wgsl`'s `join_gpu_instance`
    /// and `path_cell_coverage`) — on a 1024 × 768 target, moved by the
    /// draw's shift.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "integer pixel bounds on the target"
    )]
    fn decode_block(
        block: &[u32],
        texel_base: u32,
        origin: [f32; 2],
        shift: [i32; 2],
    ) -> cherenkov_oracle::image::F32Image {
        const SIZE: (usize, usize) = (1024, 768);
        let mut coverage = vec![0.0f32; SIZE.0 * SIZE.1];
        for record in block[BLOCK_HEADER_WORDS as usize..]
            .as_chunks::<{ GEOMETRY_WORDS as usize }>()
            .0
            .iter()
            .take(block[0] as usize)
        {
            let [w0, w1, offset] = *record;
            let x0 = (w0 & 0xffff).cast_signed() + origin[0] as i32;
            let x1 = (w0 >> 16).cast_signed() + origin[0] as i32;
            let y0 = (w1 & 0xffff).cast_signed() + origin[1] as i32;
            let sh = (((w1 >> 16) & 3) + 1).cast_signed();
            let y1 = y0 + sh;
            let (start, end) = (((w1 >> 18) & 31) as usize, ((w1 >> 23) & 31) as usize);
            let stored = (x1 - x0) as usize - (end - start);
            for y in y0..y1 {
                for x in x0..x1 {
                    let column = (x - x0) as usize;
                    let value = if offset == u32::MAX || (start..end).contains(&column) {
                        1.0
                    } else {
                        let packed = column - if column >= end { end - start } else { 0 };
                        let pixel = (y - y0) as usize * stored + packed;
                        let word = block[(texel_base + offset) as usize + pixel / 4];
                        f32::from(((word >> ((pixel % 4) * 8)) & 255) as u8) / 255.0
                    };
                    let (px, py) = (
                        usize::try_from(i64::from(x) + i64::from(shift[0])).unwrap(),
                        usize::try_from(i64::from(y) + i64::from(shift[1])).unwrap(),
                    );
                    assert!(px < SIZE.0 && py < SIZE.1, "coverage lies on the target");
                    coverage[py * SIZE.0 + px] = value;
                }
            }
        }
        cherenkov_oracle::image::F32Image {
            width: 1024,
            height: 768,
            pixels: coverage.into_iter().map(|value| [value; 4]).collect(),
        }
    }

    /// The generated road scene's two stroked roads, prepared for GPU
    /// coverage on a 1024 × 768 target.
    fn road_paths() -> Vec<crate::render::path::GpuPath> {
        let scene = cherenkov_scene::Scene::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scenes/perf/road-network-batches"),
        )
        .expect("generated road scene");
        let cherenkov_scene::Item::Layer(layer) = &scene.root.items[0] else {
            panic!("road layer")
        };
        layer
            .items
            .iter()
            .map(|item| {
                let cherenkov_scene::Item::Draw(cherenkov_scene::Draw::Stroke {
                    shape,
                    stroke,
                    ..
                }) = item
                else {
                    panic!("road stroke")
                };
                let shape = cherenkov::ShapeData::Path {
                    elements: shape.to_path().elements().into(),
                    rule: cherenkov::FillRule::NonZero,
                };
                crate::render::path::stroke::prepare(
                    &shape,
                    &stroke.into(),
                    Affine::IDENTITY,
                    crate::render::path::FLATTEN,
                    (1024.0, 768.0),
                )
                .expect("road encodes")
            })
            .collect()
    }

    /// One commit of `draws` through the lifecycle the renderer drives —
    /// touch, settle, draw, size, prologue, submit — returning the count
    /// word each draw's block holds once the prologue ran.
    fn coverage_frame(
        frame: &mut GpuCoverage,
        (device, queue, delivery): (
            &wgpu::Device,
            &wgpu::Queue,
            crate::render::shaders::ShaderDelivery,
        ),
        draws: &[&GpuDraw],
        at: Instant,
    ) -> Vec<u32> {
        frame.begin_frame(at);
        for draw in draws {
            frame.touch(draw.key);
        }
        frame.settle(true);
        for draw in draws {
            frame.draw(draw, true).expect("road draw fits");
        }
        let planned = frame.planned_bytes();
        frame.ensure(device).expect("coverage buffers fit");
        assert_eq!(
            frame.bytes(),
            planned,
            "admission budgets the arena, bounce and scratch ensure holds"
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        frame.record_prologue(device, queue, &mut encoder, delivery, None);
        let arena = frame.arena().expect("retained arena");
        let copies: Vec<_> = draws
            .iter()
            .map(|draw| (arena, u64::from(frame.entries[&draw.key].base) * 4, 4))
            .collect();
        let counts = read_back(device, queue, &copies, encoder)
            .into_iter()
            .map(|words| words[0])
            .collect();
        frame.submitted();
        counts
    }

    /// A pan re-places content every step, so each frame misses with new
    /// placements while what stays put keeps hitting. Once the first
    /// frame sized it, the arena repacks in place — moving the still
    /// road's block to the front through the bounce buffer — and no step
    /// replaces it (water-rs/waterui#4108).
    #[test]
    fn panning_coverage_reuses_its_arena() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let gpu = (&device, &queue, delivery);
        let paths = road_paths();
        let words = |path: &crate::render::path::GpuPath| {
            let mut probe = GpuCoverage::with_limits(&device.limits(), None, 0);
            probe.begin_frame(Instant::now());
            let draw = GpuDraw::new(1, 0, Affine::IDENTITY, path.clone(), (1024, 768));
            probe.draw(&draw, true).expect("road draw fits");
            probe.entries[&draw.key].words
        };
        // The moving road is the larger, so evicting its last placement
        // leaves the frontier past twice the live words and the settle
        // repacks the still road's block, which sits above it.
        let (moving, still) = if words(&paths[0]) > words(&paths[1]) {
            (&paths[0], &paths[1])
        } else {
            (&paths[1], &paths[0])
        };
        let still = GpuDraw::new(1, 0, Affine::IDENTITY, still.clone(), (1024, 768));
        let step =
            |content| GpuDraw::new(content, 0, Affine::IDENTITY, moving.clone(), (1024, 768));
        // A zero undrawn budget evicts each step's placement at the next.
        let mut frame = GpuCoverage::new(&device, None, 0, super::super::PipelineCache::default());
        let first = coverage_frame(&mut frame, gpu, &[&step(100), &still], Instant::now());
        assert!(first.iter().all(|&count| count > 0), "both roads emit");
        let arena = frame.arena().expect("sized arena").clone();
        let generation = frame.arena_generation();
        let base = frame.entries[&still.key].base;
        for content in 101..105 {
            let counts = coverage_frame(&mut frame, gpu, &[&step(content), &still], Instant::now());
            assert_eq!(counts, first, "every step emits what the first did");
            assert_eq!(
                frame.arena_generation(),
                generation,
                "the arena is never replaced"
            );
            assert_eq!(frame.arena(), Some(&arena));
        }
        assert!(
            frame.entries[&still.key].base < base && frame.arena.bounce.is_some(),
            "the still road's block moved to the front in place"
        );
    }

    fn device() -> Option<wgpu::Device> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
            .into_iter()
            .next()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .ok()
            .map(|(device, _)| device)
    }

    /// A device that takes the build's shader delivery, with default limits:
    /// the compute stroker's layout must fit the baseline storage-buffer
    /// count.
    fn delivery_device() -> Option<(
        wgpu::Device,
        wgpu::Queue,
        crate::render::shaders::ShaderDelivery,
    )> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
            .into_iter()
            .next()?;
        let backend = adapter.get_info().backend;
        let required_features = match backend {
            wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12 => {
                wgpu::Features::PASSTHROUGH_SHADERS
            }
            _ => wgpu::Features::empty(),
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            // Timestamps where the adapter has them, so the prologue's pass
            // timing is validated across every batch it splits into.
            required_features: required_features
                | wgpu::Features::SHADER_F16
                | (adapter.features() & wgpu::Features::TIMESTAMP_QUERY),
            ..wgpu::DeviceDescriptor::default()
        }))
        .ok()?;
        let delivery = crate::render::shaders::delivery(backend, &device)
            .expect("the device takes passthrough");
        Some((device, queue, delivery))
    }

    fn read_back(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        copies: &[(&wgpu::Buffer, u64, u64)],
        encoder: wgpu::CommandEncoder,
    ) -> Vec<Vec<u32>> {
        let mut encoder = encoder;
        let targets: Vec<wgpu::Buffer> = copies
            .iter()
            .map(|&(_, _, size)| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("stroke readback"),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            })
            .collect();
        for (&(source, offset, size), target) in copies.iter().zip(&targets) {
            encoder.copy_buffer_to_buffer(source, offset, target, 0, size);
        }
        queue.submit([encoder.finish()]);
        // The callback runs on wgpu's thread: panicking there aborts the
        // whole test process (the Windows nightly died as 0xc0000409 on a
        // timed-out map). Channel each result back so the test thread owns
        // every failure (#3909).
        let (tx, rx) = std::sync::mpsc::channel();
        for target in &targets {
            let tx = tx.clone();
            target.map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
        }
        drop(tx);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                // WARP rasterizes the 17k-dash coverage frame on the CPU;
                // the observed ~170 s on the Windows runner exceeded the
                // 120 s budget and aborted the map (water-rs/waterui#3909).
                // 300 s covers the software path while a genuinely hung
                // kernel still dies under nextest's watchdog.
                timeout: Some(std::time::Duration::from_secs(300)),
            })
            .expect("the stroke kernels finish");
        for _ in &targets {
            rx.recv()
                .expect("every map_async callback reports")
                .expect("map readback");
        }
        targets
            .iter()
            .map(|target| {
                let words =
                    bytemuck::cast_slice(&target.get_mapped_range(..).expect("mapped range"))
                        .to_vec();
                target.unmap();
                words
            })
            .collect()
    }

    fn unordered(value: u32) -> f32 {
        f32::from_bits(if value & 0x8000_0000 == 0 {
            !value
        } else {
            value ^ 0x8000_0000
        })
    }

    /// Strokes of every shape the encoder has to survive, as
    /// `(centerline, stroke)`.
    #[expect(
        clippy::too_many_lines,
        reason = "a table of the shapes and styles the encoder has to survive"
    )]
    fn stroke_cases() -> Vec<(kurbo::BezPath, kurbo::Stroke)> {
        use kurbo::{BezPath, Cap, Join, Stroke};
        let mut cases = Vec::new();
        let zigzag = |scale: f64| {
            let mut path = BezPath::new();
            path.move_to((60.0, 80.0));
            path.line_to((140.0 * scale, 90.0));
            path.line_to((90.0, 200.0 * scale));
            path.line_to((200.0, 160.0));
            path.line_to((200.0, 160.0));
            path.line_to((120.0, 150.0));
            path
        };
        let curvy = || {
            let mut path = BezPath::new();
            path.move_to((50.0, 300.0));
            path.curve_to((150.0, 180.0), (90.0, 420.0), (260.0, 300.0));
            path.quad_to((300.0, 200.0), (340.0, 330.0));
            path
        };
        let cusp = || {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.curve_to((220.0, 220.0), (100.0, 220.0), (220.0, 100.0));
            path
        };
        let looped = || {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.curve_to((260.0, 260.0), (40.0, 260.0), (200.0, 100.0));
            path
        };
        let degenerate = || {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.curve_to((100.0, 100.0), (200.0, 140.0), (240.0, 100.0));
            path.curve_to((300.0, 100.0), (180.0, 100.0), (260.0, 100.0));
            path
        };
        let closed = |side: f64| {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.line_to((100.0 + side, 100.0));
            path.line_to((100.0 + side, side.mul_add(0.5, 100.0)));
            path.line_to((100.0, side.mul_add(0.5, 100.0)));
            path.close_path();
            path
        };
        let triangle = || {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.line_to((300.0, 120.0));
            path.line_to((120.0, 130.0));
            path.close_path();
            path
        };
        let reversal = || {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.line_to((250.0, 100.0));
            path.line_to((150.0, 100.0));
            path
        };
        let joins = [Join::Bevel, Join::Miter, Join::Round];
        let caps = [Cap::Butt, Cap::Square, Cap::Round];
        for (n, &join) in joins.iter().enumerate() {
            for (m, &cap) in caps.iter().enumerate() {
                let width = [0.4, 7.0, 31.0][(n + m) % 3];
                let mut stroke = Stroke::new(width)
                    .with_join(join)
                    .with_miter_limit([1.0, 4.0, 10.0][n]);
                stroke.start_cap = cap;
                stroke.end_cap = caps[(m + 1) % 3];
                for path in [
                    zigzag(1.0),
                    zigzag(0.5),
                    curvy(),
                    cusp(),
                    looped(),
                    degenerate(),
                    closed(120.0),
                    triangle(),
                    reversal(),
                ] {
                    cases.push((path, stroke.clone()));
                }
            }
        }
        let patterns: [(&[f64], f64); 7] = [
            (&[20.0, 10.0], 0.0),
            (&[15.0], 4.0),
            (&[0.0, 3.0, 6.0, 2.0], 0.0),
            (&[8.0, 0.0, 4.0, 4.0], 1.0),
            (&[12.0, 5.0, 3.0], 7.0),
            (&[0.5, 0.5], 0.25),
            (&[40.0, 25.0], 33.0),
        ];
        for (n, &(pattern, offset)) in patterns.iter().enumerate() {
            for (m, &cap) in caps.iter().enumerate() {
                let stroke = Stroke::new([1.5, 6.0, 20.0][m])
                    .with_join(joins[(n + m) % 3])
                    .with_caps(cap)
                    .with_dashes(offset, pattern.iter().copied());
                for path in [
                    zigzag(1.0),
                    curvy(),
                    cusp(),
                    looped(),
                    degenerate(),
                    closed(120.0),
                ] {
                    cases.push((path, stroke.clone()));
                }
            }
        }
        // Ties on an integer rectangle, a merged and an unmerged closed
        // subpath. Offset 20 makes the dashes of [20, 10] end at s = 30k,
        // on the rectangle's vertices.
        for offset in [0.0, 5.0, 20.0, 25.0] {
            let mut path = BezPath::new();
            path.move_to((100.0, 100.0));
            path.line_to((220.0, 100.0));
            path.line_to((220.0, 160.0));
            path.line_to((100.0, 160.0));
            path.close_path();
            cases.push((path, Stroke::new(4.0).with_dashes(offset, [20.0, 10.0])));
        }
        cases
    }

    /// Mitered polylines whose every join turns by the same angle: small
    /// turns, where the miter row is the inner side's `2·s·hw`, and turns
    /// just inside and just past the miter limit, where the outer side's
    /// `hw·tan ψ` meets `ml` (design section 6.5). Each runs in a frame of
    /// its own so no other path's slack hides its join rows.
    fn miter_cases() -> Vec<(kurbo::BezPath, kurbo::Stroke)> {
        use kurbo::{BezPath, Join, Stroke, Vec2};
        let polyline = |turn: f64, alternate: bool| {
            let mut path = BezPath::new();
            // Inside the 1024-square surface at either test scale.
            let mut at = kurbo::Point::new(150.0, 420.0);
            let mut heading = 0.0_f64;
            path.move_to(at);
            for k in 0..9 {
                at += Vec2::from_angle(heading) * 50.0;
                path.line_to(at);
                heading += if alternate && k % 2 == 1 { -turn } else { turn };
            }
            path
        };
        let mut cases = Vec::new();
        for (turn, alternate) in [(0.02, false), (0.1, true), (0.6, true)] {
            for width in [3.0, 31.0] {
                cases.push((
                    polyline(turn, alternate),
                    Stroke::new(width)
                        .with_join(Join::Miter)
                        .with_miter_limit(4.0),
                ));
            }
        }
        for limit in [1.5_f64, 4.0, 10.0] {
            // A miter passes while `tan ψ < sqrt(ml² - 1)`, `ψ` half the turn.
            let edge = 2.0 * limit.mul_add(limit, -1.0).sqrt().atan();
            for turn in [edge - 1e-4, edge + 1e-4] {
                for alternate in [false, true] {
                    cases.push((
                        polyline(turn, alternate),
                        Stroke::new(31.0)
                            .with_join(Join::Miter)
                            .with_miter_limit(limit),
                    ));
                }
            }
        }
        cases
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one frame's setup, readback and assertions"
    )]
    fn stroke_segments_close_and_fit_their_bound() {
        use crate::render::path::FLATTEN;
        use cherenkov::ShapeData;
        use std::collections::HashMap;

        // The used-versus-allocated numbers below are the over-allocation
        // evidence design section 6.6 asks for; they must be visible on a
        // plain `--no-capture` run.
        let _tracing = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_test_writer()
                .with_max_level(tracing::level_filters::LevelFilter::DEBUG)
                .finish(),
        );
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let started = std::time::Instant::now();
        let cases = stroke_cases();
        // More than 16384 dashed records, so the frame's `dash_blocks`
        // exceeds 64 and `dash_scan_blocks` carries across chunks. Spread the
        // serpentine columns across the surface instead of wrapping back over
        // one 6x128 strip so `integrate_edges` does not spend O(C^3) per cell
        // across 33 stacked layers under software WARP, while bevel joins,
        // butt caps, and a frame of its own keep the bound under 128 MiB.
        // Round caps on dashes are covered by the cases above.
        let mut long = kurbo::BezPath::new();
        long.move_to((0.0, 0.0));
        for k in 1..=17_000u32 {
            let col = k / 500;
            let step = k % 500;
            let row = if col.is_multiple_of(2) {
                step / 2
            } else {
                249 - step / 2
            };
            long.line_to((
                f64::mul_add(f64::from(step % 2), 6.0, f64::from(col) * 18.0),
                f64::from(row) * 2.5,
            ));
        }
        let singles = [(
            long,
            kurbo::Stroke::new(2.0)
                .with_join(kurbo::Join::Bevel)
                .with_caps(kurbo::Cap::Butt)
                .with_dashes(0.0, [5.0, 3.0]),
        )];
        // The default device's binding limit bounds one frame, so the cases
        // go through in several.
        let miters = miter_cases();
        let mut index = 0usize;
        for chunk in cases
            .chunks(24)
            .chain(singles.chunks(1))
            .chain(miters.chunks(1))
        {
            let mut frame = uncapped(&device);
            frame.begin_frame(Instant::now());
            let mut kept = Vec::new();
            for (path, stroke) in chunk {
                let raster = Affine::translate((8.0, 8.0))
                    * Affine::scale(if index.is_multiple_of(2) { 1.0 } else { 1.5 });
                index += 1;
                let shape = ShapeData::Path {
                    elements: path.elements().into(),
                    rule: cherenkov::FillRule::NonZero,
                };
                let gpu = crate::render::path::stroke::prepare(
                    &shape,
                    stroke,
                    raster,
                    FLATTEN / raster.spectral_norm().max(1e-12),
                    (1024.0, 1024.0),
                )
                .expect("the stroke encodes");
                if gpu.strokes.is_empty() {
                    continue;
                }
                let content = u64::try_from(index).expect("case index") + 1;
                // The draw is placement-relative, so its bound is the one
                // the kernels' bbox lies in.
                let draw = GpuDraw::new(content, 0, raster, gpu, (1024, 1024));
                frame
                    .draw(&draw, true)
                    .unwrap_or_else(|error| panic!("case {index} draws: {error:?}"));
                kept.push((index, draw.path));
            }
            // A NaN tail past `seg_total` catches a chord written beyond
            // the last path's segments: `dispatch` reuses a large enough
            // buffer as is, so the tail sits inside the bound buffer.
            // The other buffers are stubs `sized_buffer` replaces.
            let guard = u64::from(frame.batch.seg_total).max(1) * 16 + 256 * 16;
            let stub = |label| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: 4,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_DST
                        | wgpu::BufferUsages::COPY_SRC
                        | wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::INDIRECT,
                    mapped_at_creation: false,
                })
            };
            frame.buffers = Some(Buffers {
                segments: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("cov segments"),
                    size: guard,
                    usage: wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_DST
                        | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                params: stub("cov params"),
                elements: stub("cov elements"),
                paths: stub("cov paths"),
                coverage: Some(stub("cov scratch")),
                strokes: stub("cov strokes"),
                args: stub("cov args"),
                work: Some(stub("cov work")),
                #[cfg(target_vendor = "apple")]
                mtl: None,
            });
            frame.ensure(&device).expect("coverage buffers fit");
            let scratch = frame.batch.stroke_scratch();
            let region_bytes = (frame.batch.totals.stroke_end_words() * 4).max(4);
            let snapshot = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("stroke scratch snapshot"),
                size: region_bytes,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            frame.stroke_snapshot = Some((snapshot.clone(), region_bytes));
            let mut encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            frame.record_prologue(&device, &queue, &mut encoder, delivery, None);
            frame.stroke_snapshot = None;
            let buffers = frame.buffers.as_ref().expect("buffers sized");
            // Every slot starts as NaN, so an unwritten chord cannot pass as
            // geometry.
            let nan = vec![0x7fc0_0000u32; usize::try_from(buffers.segments.size() / 4).unwrap()];
            queue.write_buffer(&buffers.segments, 0, bytemuck::cast_slice(&nan));
            let path_bytes = frame.paths.len() as u64 * PATH_WORDS as u64 * 4;
            let copies = [
                (&buffers.segments, 0, buffers.segments.size()),
                (&snapshot, 0, region_bytes),
                (buffers.work.as_ref().expect("work sized"), 0, 20),
                (&buffers.paths, 0, path_bytes),
            ];
            let words = read_back(&device, &queue, &copies, encoder);
            let [segments, region, work, paths] = &words[..] else {
                unreachable!("four readbacks")
            };
            let (bins_used, fragments_used) = (work[0], work[1]);
            let bins_bound: usize = kept.iter().map(|(_, gpu)| gpu.bound.bins).sum();
            let fragments_bound: usize = kept.iter().map(|(_, gpu)| gpu.bound.fragments).sum();
            assert!(
                (bins_used as usize) <= bins_bound,
                "bins {bins_used} > {bins_bound}"
            );
            assert!(
                (fragments_used as usize) <= fragments_bound,
                "fragments {fragments_used} > {fragments_bound}"
            );
            tracing::debug!(
                bins_used,
                bins_bound,
                fragments_used,
                fragments_bound,
                "stroke bins"
            );
            let mut chord_used_total = 0usize;
            let mut chord_bound_total = 0usize;
            let mut staged_used = 0usize;
            let mut staged_bound = 0usize;
            for (path_index, (case, gpu)) in kept.iter().enumerate() {
                let record = &paths[path_index * PATH_WORDS..(path_index + 1) * PATH_WORDS];
                let seg_base = record[10] as usize;
                let seg_bound = record[11] as usize;
                assert_eq!(seg_bound, gpu.bound.segments);
                let dashed = gpu.dash.as_deref();
                let first = record[36] as usize;
                let count = gpu.strokes.len();
                // Chords the kernels wrote for this path.
                let written = if let Some(dash) = dashed {
                    let mut chords = 0usize;
                    let mut fragments = 0usize;
                    let mut dash_count = 0usize;
                    staged_bound += dash.stage_total;
                    for rel in 0..count {
                        let j = first + rel - scratch.dash_first as usize;
                        let w = scratch.dash_words_base as usize + j * DASH_RECORD_WORDS as usize;
                        let staged = region[w + 4] as usize;
                        let stage_cap = frame.strokes[first + rel].head[1] as usize;
                        assert!(
                            staged <= stage_cap,
                            "case {case}: record {rel} staged {staged} > {stage_cap}"
                        );
                        fragments += staged;
                        chords += region[w + 5] as usize;
                        let head = frame.strokes[first + rel].head;
                        let stage_first = (record[44] + head[3]) as usize;
                        for k in 0..staged {
                            let at = scratch.staging_base as usize
                                + (stage_first + k) * STAGE_WORDS as usize;
                            if region[at + 2] & FRAG_START_CAP != 0 || head[0] & CLOSE != 0 {
                                dash_count += 1;
                            }
                        }
                    }
                    assert!(
                        fragments <= dash.fragments,
                        "case {case}: fragments {fragments} > {}",
                        dash.fragments
                    );
                    assert!(
                        chords <= seg_bound,
                        "case {case}: chords {chords} > {seg_bound}"
                    );
                    assert!(
                        dash_count <= dash.dashes,
                        "case {case}: dashes {dash_count} > {}",
                        dash.dashes
                    );
                    staged_used += fragments;
                    tracing::debug!(
                        case,
                        fragments,
                        fragment_bound = dash.fragments,
                        staged_bound = dash.stage_total,
                        dashes = dash_count,
                        dash_bound = dash.dashes,
                        chords,
                        chord_bound = seg_bound,
                        "dashed stroke"
                    );
                    chords
                } else {
                    tracing::debug!(case, chords = seg_bound, "undashed stroke");
                    seg_bound
                };
                chord_used_total += written;
                chord_bound_total += seg_bound;
                let mut balance: HashMap<(u32, u32), i64> = HashMap::new();
                for slot in seg_base..seg_base + seg_bound {
                    let chord = &segments[slot * 4..slot * 4 + 4];
                    if slot < seg_base + written {
                        assert!(
                            chord.iter().all(|&bits| f32::from_bits(bits).is_finite()),
                            "case {case}: chord slot {} is not finite",
                            slot - seg_base
                        );
                        *balance.entry((chord[0], chord[1])).or_default() += 1;
                        *balance.entry((chord[2], chord[3])).or_default() -= 1;
                    } else {
                        assert!(
                            chord.iter().all(|&bits| f32::from_bits(bits).is_nan()),
                            "case {case}: slot {} past the written chords was touched",
                            slot - seg_base
                        );
                    }
                }
                assert!(
                    balance.values().all(|&n| n == 0),
                    "case {case}: chords do not close"
                );
                let [x0, y0, x1, y1] = [0, 1, 2, 3].map(|a| unordered(record[a]));
                let rect = gpu.bound.rect;
                assert!(
                    x0 >= rect[0] && y0 >= rect[1] && x1 <= rect[2] && y1 <= rect[3],
                    "case {case}: bbox ({x0}, {y0}, {x1}, {y1}) outside {rect:?}"
                );
            }
            // The NaN tail past `seg_total` must be untouched.
            assert!(
                segments[frame.batch.seg_total as usize * 4..]
                    .iter()
                    .all(|&word| f32::from_bits(word).is_nan()),
                "a chord wrote past the last path's segments"
            );
            tracing::debug!(
                chord_used_total,
                chord_bound_total,
                staged_used,
                staged_bound,
                cases = kept.len(),
                elapsed = ?started.elapsed(),
                "stroke chords"
            );
        }
    }

    #[test]
    fn superseded_content_evicts_prior_frame_placement_without_growing_arena() {
        let Some(device) = device() else {
            return;
        };
        let path_at = |scale: f64| {
            let raster = Affine::scale(scale);
            crate::render::path::prepare_gpu(
                &[
                    PathEl::MoveTo(Point::new(0.0, 0.0)),
                    PathEl::LineTo(Point::new(512.0, 0.0)),
                    PathEl::LineTo(Point::new(512.0, 512.0)),
                    PathEl::LineTo(Point::new(0.0, 512.0)),
                    PathEl::ClosePath,
                ],
                raster,
                (1024.0, 1024.0),
            )
        };
        // Large undrawn budget so `evict_undrawn` alone would retain many dead frames.
        let mut frame = GpuCoverage::with_limits(&device.limits(), None, 128 << 20);
        let draw0 = GpuDraw::new(42, 0, Affine::scale(1.0), path_at(1.0), (1024, 1024));
        frame.begin_frame(Instant::now());
        frame.settle(true);
        frame.draw(&draw0, true).expect("frame 0 fits");
        frame.ensure(&device).expect("frame 0 ensure");
        frame.submitted();
        let initial_words = frame.arena.words;
        assert_eq!(frame.entries.len(), 1);

        // Scaling the same content across frames supersedes its undrawn entry
        // immediately rather than accumulating dead copies up to the undrawn budget.
        for step in 1..=8 {
            let s = f64::from(step).mul_add(0.001, 1.0);
            let draw = GpuDraw::new(42, 0, Affine::scale(s), path_at(s), (1024, 1024));
            frame.begin_frame(Instant::now());
            frame.touch(draw.key);
            frame.settle(true);
            frame.draw(&draw, true).expect("scaled frame fits");
            frame.ensure(&device).expect("scaled frame ensure");
            frame.submitted();
            assert_eq!(
                frame.entries.len(),
                1,
                "step {step}: prior placement evicted"
            );
            assert_eq!(
                frame.undrawn_bytes, 0,
                "step {step}: zero undrawn dead bytes"
            );
            assert_eq!(
                frame.arena.words, initial_words,
                "step {step}: arena never grows for one scaling path"
            );
        }
    }

    #[test]
    fn large_scratch_growth_uses_gentle_headroom() {
        let limit = 256 << 20;
        // Below 512 KiB: 2x doubling.
        assert_eq!(
            grown_size(Some(256 << 10), (256 << 10) + 16, limit),
            512 << 10
        );
        // At/above 512 KiB: 1.125x headroom instead of doubling, staying 4-byte aligned for storage bindings.
        assert_eq!(grown_size(Some(40 << 20), (40 << 20) + 16, limit), 45 << 20);
        let non_16_aligned = 30_588_600;
        let grown = grown_size(Some(non_16_aligned), non_16_aligned + 16, limit);
        assert_eq!(grown % wgpu::COPY_BUFFER_ALIGNMENT, 0);
        assert_eq!(grown, 34_412_176);
    }

    #[test]
    fn fill_cells_packs_all_widths_and_two_level_radix_threshold_holds() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        // Narrow and unaligned strip cells (widths 1..=7 and 13 across 1..=4
        // rows on a > 32px canvas so `classify` emits 4-row strip cells rather
        // than the <= 32x32 box fast path) exercise every byte-packing branch
        // in `fill_cells`.
        for width in [1_u32, 2, 3, 4, 5, 6, 7, 13] {
            for height in [1_u32, 2, 3, 4] {
                let w = f64::from(width);
                let h = f64::from(height);
                let path = crate::render::path::prepare_gpu(
                    &[
                        PathEl::MoveTo(Point::new(10.25, 4.0)),
                        PathEl::LineTo(Point::new(10.25 + w, 4.0)),
                        PathEl::LineTo(Point::new(10.25 + w, 4.0 + h)),
                        PathEl::LineTo(Point::new(10.25, 4.0 + h)),
                        PathEl::ClosePath,
                    ],
                    Affine::IDENTITY,
                    (128.0, 64.0),
                );
                let draw = GpuDraw::new(901, 0, Affine::IDENTITY, path, (128, 64));
                let mut frame = uncapped(&device);
                frame.begin_frame(Instant::now());
                frame.draw(&draw, true).expect("rect fits");
                let limit = frame.limit.bytes;
                let (images, _) =
                    coverage_blocks(&mut frame, (&device, &queue, delivery), &[draw], limit);
                let image = &images[0];
                for dy in 0..4_u32 {
                    let y = (4 + dy) as usize;
                    let left = image.pixels[y * image.width as usize + 10][0];
                    let right = image.pixels[y * image.width as usize + 10 + width as usize][0];
                    if dy < height {
                        assert!(
                            (left - 0.75).abs() <= 2.0 / 255.0,
                            "w={width} h={height} dy={dy}: left={left}"
                        );
                        assert!(
                            (right - 0.25).abs() <= 2.0 / 255.0,
                            "w={width} h={height} dy={dy}: right={right}"
                        );
                    } else {
                        assert_eq!(left, 0.0, "w={width} h={height} dy={dy}: outside y");
                    }
                }
            }
        }
    }

    #[test]
    fn empty_tile_interior_spans_cover_nonzero_and_evenodd() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        // Two concentric rectangles on a 128x128 surface spanning multiple 16x4
        // tiles horizontally and vertically:
        // - Outer [4.5, 4.5]..[100.5, 61.5] exercises full 4-row empty tiles,
        //   a partial bottom strip (`sh < 4`), and mixed-row empty tiles where
        //   only a subset of rows in a 4-row strip are inside.
        // - Inner [20.5, 16.5]..[84.5, 48.5] wound in the same direction raises
        //   interior winding to 2 across empty tiles (`NonZero` = 1, `EvenOdd` = 0).
        let mut elements = Vec::new();
        for &(x0, y0, x1, y1) in &[(4.5, 4.5, 100.5, 61.5), (20.5, 16.5, 84.5, 48.5)] {
            elements.extend([
                PathEl::MoveTo(Point::new(x0, y0)),
                PathEl::LineTo(Point::new(x1, y0)),
                PathEl::LineTo(Point::new(x1, y1)),
                PathEl::LineTo(Point::new(x0, y1)),
                PathEl::ClosePath,
            ]);
        }
        let path = crate::render::path::prepare_gpu(&elements, Affine::IDENTITY, (128.0, 128.0));
        for rule in [0u32, 1u32] {
            let draw = GpuDraw::new(
                902 + u64::from(rule),
                rule,
                Affine::IDENTITY,
                path.clone(),
                (128, 128),
            );
            let mut frame = uncapped(&device);
            frame.begin_frame(Instant::now());
            frame.draw(&draw, true).expect("rect fits");
            let limit = frame.limit.bytes;
            let (images, _) =
                coverage_blocks(&mut frame, (&device, &queue, delivery), &[draw], limit);
            let image = &images[0];
            let sample = |x: usize, y: usize| image.pixels[y * image.width as usize + x][0];
            // Outer-only empty tiles (winding == 1): covered under both rules.
            for (x, y) in [(52, 8), (52, 12), (52, 52), (52, 58)] {
                assert_eq!(
                    sample(x, y),
                    1.0,
                    "rule={rule}: outer empty-tile interior ({x},{y}) must be covered"
                );
            }
            // Inner doubly-wound empty tiles (winding == 2): 1.0 for NonZero, 0.0 for EvenOdd.
            let expected_inner = if rule == 0 { 1.0 } else { 0.0 };
            for (x, y) in [(36, 24), (52, 32), (68, 40)] {
                assert_eq!(
                    sample(x, y),
                    expected_inner,
                    "rule={rule}: inner empty-tile interior ({x},{y}) mismatch"
                );
            }
            // Outside the outer rectangle: uncovered under both rules.
            assert_eq!(sample(2, 2), 0.0, "rule={rule}: outside must be empty");
            assert_eq!(
                sample(52, 63),
                0.0,
                "rule={rule}: below bottom must be empty"
            );
        }
    }

    #[test]
    fn subpixel_transform_drift_reuses_resident_coverage() {
        let Some(device) = device() else {
            return;
        };
        let square = |edge: f64, raster: Affine, surface: (f64, f64)| {
            crate::render::path::prepare_gpu(
                &[
                    PathEl::MoveTo(Point::new(0.0, 0.0)),
                    PathEl::LineTo(Point::new(edge, 0.0)),
                    PathEl::LineTo(Point::new(edge, edge)),
                    PathEl::LineTo(Point::new(0.0, edge)),
                    PathEl::ClosePath,
                ],
                raster,
                surface,
            )
        };
        let drift_step = 1.0 / 1_048_576.0;
        let drift_about = |cx: f64, cy: f64, frame: u32| {
            let s = (f64::from(frame) + 1.0).mul_add(drift_step, 1.0);
            Affine::translate((cx, cy)) * Affine::scale(s) * Affine::translate((-cx, -cy))
        };

        // Both unclipped (within surface) and clipped (extending past surface)
        // entries reuse their resident block across 150 frames of 2^-20 drift.
        for &(clipped, edge, base_raster, surface) in &[
            (
                false,
                360.0,
                Affine::scale(5.0) * Affine::translate((10.0, 10.0)),
                (2752_u32, 2064_u32),
            ),
            (
                true,
                768.0,
                Affine::translate((-20.0, -20.0)) * Affine::scale(2.75),
                (2064_u32, 2064_u32),
            ),
        ] {
            let mut cov = GpuCoverage::with_limits(&device.limits(), None, 128 << 20);
            let surf_f = (f64::from(surface.0), f64::from(surface.1));
            let p0 = square(edge, base_raster, surf_f);
            assert_eq!(p0.bound.clipped, clipped);
            let d0 = GpuDraw::new(77, 0, base_raster, p0, surface);
            cov.begin_frame(Instant::now());
            cov.settle(true);
            cov.draw(&d0, true).expect("frame 0");
            assert_eq!(cov.generated(), 1);
            assert!(cov.has_misses());
            cov.ensure(&device).expect("ensure");
            cov.encoded = true;
            cov.submitted();

            let (cx, cy) = (surf_f.0 * 0.5, surf_f.1 * 0.5);
            for f in [0_u32, 30, 149] {
                let r = drift_about(cx, cy, f) * base_raster;
                let p = square(edge, r, surf_f);
                let d = GpuDraw::new(77, 0, r, p, surface);
                cov.begin_frame(Instant::now());
                cov.touch_draw(&d);
                cov.settle(true);
                cov.draw(&d, true).expect("drifted frame");
                assert_eq!(
                    cov.generated(),
                    0,
                    "clipped={clipped} frame={f}: sub-0.20px drift must reuse resident entry"
                );
                assert!(!cov.has_misses());
            }

            // A different fill rule for the same content must never alias.
            let p_eo = square(edge, base_raster, surf_f);
            let d_eo = GpuDraw::new(77, 1, base_raster, p_eo, surface);
            cov.begin_frame(Instant::now());
            cov.touch_draw(&d_eo);
            cov.settle(true);
            cov.draw(&d_eo, true).expect("evenodd miss");
            assert_eq!(cov.generated(), 1, "different fill rule must miss");
            cov.ensure(&device).expect("ensure");
            cov.encoded = true;
            cov.submitted();

            // A perceptible scale jump (> 0.20 px at corners) must miss.
            let r_big = Affine::scale(1.01) * base_raster;
            let p_big = square(edge, r_big, surf_f);
            let d_big = GpuDraw::new(77, 0, r_big, p_big, surface);
            cov.begin_frame(Instant::now());
            cov.touch_draw(&d_big);
            cov.settle(true);
            cov.draw(&d_big, true).expect("large scale miss");
            assert_eq!(cov.generated(), 1, "perceptible scale jump must miss");
        }
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn hit_streak_releases_large_idle_scratch_preserving_single_replay() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let surface = (2048u32, 2048u32);
        let mut els = Vec::new();
        for i in 0..400 {
            let x = f64::from(i % 20).mul_add(96.0, 16.0);
            let y = f64::from(i / 20).mul_add(96.0, 16.0);
            els.push(PathEl::MoveTo(Point::new(x, y)));
            els.push(PathEl::LineTo(Point::new(x + 64.0, y)));
            els.push(PathEl::LineTo(Point::new(x + 64.0, y + 64.0)));
            els.push(PathEl::LineTo(Point::new(x, y + 64.0)));
            els.push(PathEl::ClosePath);
        }
        let path = crate::render::path::prepare_gpu(
            &els,
            Affine::IDENTITY,
            (f64::from(surface.0), f64::from(surface.1)),
        );
        let draw = GpuDraw::new(42, 0, Affine::IDENTITY, path, surface);
        let mut cov = GpuCoverage::new(
            &device,
            None,
            64 << 20,
            super::super::PipelineCache::default(),
        );
        let t0 = Instant::now();
        let interval = Duration::from_secs(1);

        cov.begin_frame(t0);
        cov.touch_draw(&draw);
        cov.settle(true);
        cov.draw(&draw, true).expect("miss");
        let mut anchor = Instance::new(0);
        cov.write_draw(0, 0, &mut anchor);
        cov.ensure(&device).expect("ensure");
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        cov.record_prologue(&device, &queue, &mut enc, delivery, None);
        queue.submit([enc.finish()]);
        cov.submitted();
        assert!(
            cov.generation_resident_bytes() >= IDLE_SCRATCH_THRESHOLD,
            "test path should allocate >= 512 KiB scratch"
        );
        let arena_bytes = cov.arena().expect("arena").size();

        for hit in 1..IDLE_HIT_FRAMES {
            cov.begin_frame(t0 + Duration::from_millis(8 * u64::from(hit)));
            cov.touch_draw(&draw);
            cov.settle(true);
            cov.draw(&draw, true).expect("hit");
            assert_eq!(cov.generated(), 0);
            cov.submitted();
            assert!(
                cov.buffers.is_some(),
                "hit {hit} must retain scratch before IDLE_HIT_FRAMES"
            );
            assert_eq!(cov.idle_deadline(interval), Some(t0 + interval));
        }

        cov.begin_frame(t0 + Duration::from_millis(8 * u64::from(IDLE_HIT_FRAMES)));
        cov.touch_draw(&draw);
        cov.settle(true);
        cov.draw(&draw, true).expect("hit");
        assert_eq!(cov.generated(), 0);
        cov.submitted();
        assert!(
            cov.buffers
                .as_ref()
                .is_none_or(|b| b.coverage.is_none() && b.work.is_none()),
            "hit streak must release large idle scratch (coverage + work)"
        );
        assert!(
            cov.generation_resident_bytes() < IDLE_SCRATCH_THRESHOLD,
            "retained tiny scratch must stay below IDLE_SCRATCH_THRESHOLD"
        );
        assert_eq!(cov.arena().expect("arena stays").size(), arena_bytes);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies direct Metal prologue output parity with wgpu and async arena shrink end to end"
    )]
    fn direct_metal_prologue_matches_wgpu_and_shrinks_single_entry_arena() {
        let Some((device, queue, delivery)) = delivery_device() else {
            return;
        };
        let Some(mut fast) = super::super::metal_fast::MetalFastPass::new(&device, false) else {
            return;
        };
        let surface = (2048u32, 2048u32);
        let mut els = Vec::new();
        for i in 0..80 {
            let off = f64::from(i).mul_add(24.0, -60.0);
            els.push(PathEl::MoveTo(Point::new(off, -40.0)));
            els.push(PathEl::LineTo(Point::new(off + 12.0, -40.0)));
            els.push(PathEl::LineTo(Point::new(off + 1900.0, 2100.0)));
            els.push(PathEl::LineTo(Point::new(off + 1888.0, 2100.0)));
            els.push(PathEl::ClosePath);
        }
        let path = crate::render::path::prepare_gpu(
            &els,
            Affine::IDENTITY,
            (f64::from(surface.0), f64::from(surface.1)),
        );
        assert!(path.bound.clipped, "expected clipped path");
        let draw = GpuDraw::new(99, 0, Affine::IDENTITY, path, surface);

        let run_header = |use_metal: bool, fast: &mut super::super::metal_fast::MetalFastPass| {
            let mut cov = GpuCoverage::new(
                &device,
                None,
                64 << 20,
                super::super::PipelineCache::default(),
            );
            cov.begin_frame(Instant::now());
            cov.touch_draw(&draw);
            cov.settle(true);
            cov.draw(&draw, true).expect("miss");
            let mut anchor = Instance::new(0);
            cov.write_draw(0, 0, &mut anchor);
            cov.ensure(&device).expect("ensure");
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            if use_metal {
                assert!(!matches!(
                    cov.record_prologue_metal(fast, &mut enc, false),
                    super::super::FastEncode::Skipped
                ));
            } else {
                cov.record_prologue(&device, &queue, &mut enc, delivery, None);
            }
            queue.submit([enc.finish()]);
            cov.submitted();
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
            let rb = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("hdr rb"),
                size: 16,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut cpy = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            cpy.copy_buffer_to_buffer(cov.arena().expect("arena"), 0, &rb, 0, 12);
            queue.submit([cpy.finish()]);
            rb.slice(..).map_async(wgpu::MapMode::Read, |_| {});
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
            let mapped = rb.slice(..).get_mapped_range().expect("map header");
            let hdr: [u32; 3] = [
                u32::from_le_bytes(mapped[0..4].try_into().unwrap()),
                u32::from_le_bytes(mapped[4..8].try_into().unwrap()),
                u32::from_le_bytes(mapped[8..12].try_into().unwrap()),
            ];
            drop(mapped);
            rb.unmap();
            (cov, hdr)
        };

        let (_, wgpu_hdr) = run_header(false, &mut fast);
        let (mut metal_cov, metal_hdr) = run_header(true, &mut fast);
        assert_eq!(
            metal_hdr, wgpu_hdr,
            "direct Metal SIMD prologue must emit exact same header counts as wgpu"
        );
        let initial_arena_bytes = metal_cov.arena().expect("arena").size();
        assert!(
            initial_arena_bytes >= ASYNC_SHRINK_MIN_SAVED_BYTES,
            "test path should start with >= 512 KiB arena"
        );

        metal_cov.begin_frame(Instant::now());
        metal_cov.touch_draw(&draw);
        metal_cov.settle(true);
        metal_cov.draw(&draw, true).expect("hit");
        let mut anchor = Instance::new(0);
        metal_cov.write_draw(0, 0, &mut anchor);
        metal_cov.ensure(&device).expect("ensure shrink");
        let shrunk_arena_bytes = metal_cov.arena().expect("shrunk arena").size();
        assert!(
            shrunk_arena_bytes + ASYNC_SHRINK_MIN_SAVED_BYTES <= initial_arena_bytes,
            "async shrink should reclaim >= 512 KiB (initial={initial_arena_bytes}, shrunk={shrunk_arena_bytes})"
        );
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        assert!(!matches!(
            metal_cov.record_prologue_metal(&mut fast, &mut enc, false),
            super::super::FastEncode::Skipped
        ));
        queue.submit([enc.finish()]);
        metal_cov.submitted();
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
    }
}
