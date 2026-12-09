//! Banded rendering from sparse, winding-resolved coverage runs.

use super::coverage::{Compiler, Run, Source};
use arrayvec::ArrayVec;
use half::slice::HalfFloatSliceExt;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
#[cfg(feature = "shaders")]
use std::array::from_fn;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::ops::Range;
#[cfg(feature = "shaders")]
use std::slice::from_mut;
use std::sync::atomic::{AtomicUsize, Ordering};

use cherenkov::FillRule;
use cherenkov_simd::math::erf4;

use crate::render::bins::{FrameIndex, FrameMeter, Selection, SelectionBuffer};
#[cfg(feature = "shaders")]
use crate::render::lower::ContentEffectRun;
use crate::render::lower::{
    BoxClip, CaptureItem, ClipMask, ClipRef, FrameFilter, IRect, Item, SampleEffect, SdfEffect,
    SdfKind, UnionSample,
};
use crate::render::paint::PaintData;
use crate::render::shadow;
use crate::render::tiles::EdgeTiles;
use crate::{Band as BandOut, BandPixels};
#[cfg(feature = "shaders")]
use cherenkov::BlendSpace;
use cherenkov::{OffscreenFormat, RenderError};
#[cfg(feature = "shaders")]
use cherenkov_shader::lanes::{Host, ImageOp, LANES, Lanes, Mask};
use cherenkov_simd::math::{exp4, ln4};
use fearless_simd::{Select, Simd, SimdBase, SimdFloat, SimdInterleaved, f32x4};
use filtrate_core::space::{
    P3_TO_SRGB, SRGB_ENCODED_BREAK, SRGB_GAMMA, SRGB_INVERSE_GAMMA, SRGB_LINEAR_BREAK, SRGB_OFFSET,
    SRGB_SCALE, SRGB_SLOPE, SRGB_TO_P3,
};
#[cfg(feature = "shaders")]
use filtrate_core::space::{from_srgb, to_srgb};
use filtrate_core::{CpuFilterError, CpuImage, WorkingSpace};

/// Rows per rasterization band.
pub const BAND_H: usize = 16;

/// Texel rows a reduced capture keeps past the rows its sampled device
/// rows' bilinear taps reach, on each side: a tap that float rounding
/// moves across a texel boundary still lands on a kept row.
pub const SAMPLE_MARGIN: usize = 1;

/// The run length one span paint evaluation covers: a longer run is
/// evaluated and composited in `SPAN_CHUNK`-pixel pieces against one
/// stack-resident buffer.
const SPAN_CHUNK: usize = 64;

/// One worker's reusable raster and filter buffers.
///
/// Retained across frames on the renderer (at most one per worker) so workers
/// reuse their L2-hot band buffer and coverage compiler without per-frame
/// `mmap`/`munmap` and TLB shootdowns. Excess filter/capture buffers and
/// query-scratch charges are released at the end of every pass.
pub struct Scratch {
    /// Sparse compiler storage, reused across bands and frames.
    coverage: Compiler,
    /// Isolation-stack colour buffers currently in use.
    stack: Vec<Plane>,
    buffers: Buffers,
    /// This band's captured backdrops, by group id.
    captures: Captures,
}

/// Cached 256-entry linear `f16` blend lookup table for a solid glyph colour
/// over a constant linear `f16` band background (`lut[c] = fg*(c/255) + bg*(1 - sa*c/255)`).
#[repr(C, align(64))]
struct GlyphLut {
    fg_bits: [u32; 4],
    bg_bits: [u16; 4],
    table: [[half::f16; 4]; 256],
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    table_u64: [u64; 256],
}

impl GlyphLut {
    fn get_or_build_inner(
        slot: &mut Option<Box<Self>>,
        fg: [f32; 4],
        bg_f16: [half::f16; 4],
    ) -> &Self {
        let fg_bits = fg.map(f32::to_bits);
        let bg_bits = bg_f16.map(half::f16::to_bits);
        let lut = slot.get_or_insert_with(|| {
            Box::new(Self {
                fg_bits: [u32::MAX; 4],
                bg_bits: [u16::MAX; 4],
                table: [[half::f16::ZERO; 4]; 256],
                #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
                table_u64: [0; 256],
            })
        });
        if lut.fg_bits != fg_bits || lut.bg_bits != bg_bits {
            let bg = bg_f16.map(f32::from);
            let sa = fg[3];
            let inv_255 = 1.0_f32 / 255.0_f32;
            lut.table[0] = bg_f16;
            #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
            {
                let b = bg_f16.map(half::f16::to_bits);
                lut.table_u64[0] = u64::from(b[0])
                    | (u64::from(b[1]) << 16)
                    | (u64::from(b[2]) << 32)
                    | (u64::from(b[3]) << 48);
            }
            for c in 1u8..=255u8 {
                let cov = f32::from(c) * inv_255;
                let inv = sa.mul_add(-cov, 1.0);
                let px = [
                    half::f16::from_f32(fg[0].mul_add(cov, bg[0] * inv)),
                    half::f16::from_f32(fg[1].mul_add(cov, bg[1] * inv)),
                    half::f16::from_f32(fg[2].mul_add(cov, bg[2] * inv)),
                    half::f16::from_f32(fg[3].mul_add(cov, bg[3] * inv)),
                ];
                let idx = usize::from(c);
                lut.table[idx] = px;
                #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
                {
                    let b = px.map(half::f16::to_bits);
                    lut.table_u64[idx] = u64::from(b[0])
                        | (u64::from(b[1]) << 16)
                        | (u64::from(b[2]) << 32)
                        | (u64::from(b[3]) << 48);
                }
            }
            lut.fg_bits = fg_bits;
            lut.bg_bits = bg_bits;
        }
        lut
    }

    fn get_or_build(
        slot: &mut Option<Box<Self>>,
        fg: [f32; 4],
        bg_f16: [half::f16; 4],
    ) -> &[[half::f16; 4]; 256] {
        &Self::get_or_build_inner(slot, fg, bg_f16).table
    }

    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    fn get_or_build_u64(
        slot: &mut Option<Box<Self>>,
        fg: [f32; 4],
        bg_f16: [half::f16; 4],
    ) -> &[u64; 256] {
        &Self::get_or_build_inner(slot, fg, bg_f16).table_u64
    }
}

struct Buffers {
    free: Vec<Vec<[f32; 4]>>,
    coverage: Vec<Compiler>,
    clips: Vec<ClipScratch>,
    clip_charge: u64,
    /// Live colour-buffer bytes and their peak for the current band.
    meter: Meter,
    /// Expanded-window query scratch: each `run` depth's item selection.
    /// Slots keep their capacity across sibling scopes and bands.
    sel_items: Vec<SelectionBuffer>,
    /// The capacity each charged slot has been accounted for, in
    /// cells — a selection's capacity only grows, so the delta is the
    /// heap growth. Index `sel_items.len()` is the outer Vec's charge.
    sel_charge: Vec<usize>,
    /// `sel_items`'s own allocation, charged at capacity.
    sel_items_charge: usize,
    /// Reusable per-worker scratch for [`Band::long_polyline`].
    poly_raw: [Vec<(f32, f32)>; 4],
    /// Reusable zeroed per-column coverage accumulator for [`Band::long_polyline`].
    poly_cov: Vec<f32>,
    /// Cached 256-entry blend LUT for disjoint solid glyph bands.
    glyph_lut: Option<Box<GlyphLut>>,
    /// Zero-maintained 16 KiB per-worker 8-bit glyph coverage band; every
    /// non-zero byte written during a band is cleared as it streams out.
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    cov_band: Option<Box<[u8; BAND_H * 1024]>>,
}

struct BandScratch<'a> {
    stack: &'a mut Vec<Plane>,
    buffers: &'a mut Buffers,
    captures: &'a mut Captures,
}

/// Live pixel-buffer accounting: pixels held across a band's run.
#[derive(Default)]
struct Meter {
    live: usize,
    /// `live` at reset: the caller's own band buffer, not capture cost.
    base: usize,
    peak: usize,
    /// Whether a backdrop capture ran in the band being metered.
    captured: bool,
}

/// One isolation level's pixels: premultiplied in `space`.
struct Plane {
    /// The level's pixels.
    buf: Vec<[f32; 4]>,
    /// The level's storage space.
    space: cherenkov::BlendSpace,
}

/// The rows one group's captured backdrop holds this band, on the
/// capture grid: texel `i` covers the device interval `[i/s, (i+1)/s)`.
struct Capture {
    /// `w × rows` premultiplied texels starting at texel row `y0`.
    buf: Vec<[f32; 4]>,
    /// The capture scale `s`.
    scale: cherenkov::CaptureScale,
    /// First kept texel row.
    y0: usize,
    /// Kept texel row count.
    rows: usize,
    /// First texel column (the capture region's `x0`).
    x0: usize,
    /// Row stride (the capture region's width in texels).
    w: usize,
    /// The capture region's first texel row (`region.y0`) on the
    /// device-anchored capture grid — a multiple of `2^(n−1)` on an
    /// `n`-level capture. `y0` is an absolute grid row like it; each
    /// deeper level's `CaptureLevel::y0` counts from this origin's
    /// level-k row `ry0 / 2^k`.
    ry0: usize,
    /// The capture region's height in texels: with `w`, the
    /// `backdrop_size` a backdrop shader reads.
    #[cfg(feature = "shaders")]
    rh: usize,
    /// The pyramid's deeper levels: `levels[k − 1]` holds level `k`'s
    /// kept texel rows, `k` in `1..n`; empty on a one-level capture.
    levels: Vec<CaptureLevel>,
    /// The device rows `[y0, y1)` this band's samples read.
    device_rows: (usize, usize),
    /// The device columns `[x0, x1)` the region's texels cover.
    device_cols: (usize, usize),
    /// The group's working space, which every level's rows are stored
    /// and averaged in; [`Capture::read`] returns a read in the linear
    /// working space.
    space: cherenkov::BlendSpace,
}

impl Capture {
    /// A read of the capture — `raw`, averaged in the group's working
    /// space — in the linear working space effects see.
    #[expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level"
    )]
    #[inline(always)]
    fn read<S: Simd>(&self, simd: S, raw: [f32; 4]) -> [f32; 4] {
        move_space(simd, raw, self.space, cherenkov::BlendSpace::Linear)
    }
}

/// A pyramid level's kept rows: level `k`'s texels, `w` columns wide
/// (the level's spec extent), starting at level-k row `y0`.
struct CaptureLevel {
    /// `w × rows` premultiplied texels starting at level-k row `y0`.
    buf: Vec<[f32; 4]>,
    /// First kept level-k row, in level-k texels counting from the
    /// region's level-k origin.
    y0: usize,
    /// Kept level-k row count.
    rows: usize,
    /// The level's spec width in texels (`⌈w / 2^k⌉`).
    w: usize,
}

/// Where one capture lands for a surface band (see [`capture_rows`]).
#[derive(Clone, Copy, Debug)]
struct CaptureRows {
    /// The device rows the band's samples read: the union's rows within
    /// the capture's reach of the band.
    device: (usize, usize),
    /// The capture texel rows kept for them.
    kept: (usize, usize),
    /// The device rows the run window must hold for the chain's window
    /// around the kept texels, before clamping to the region.
    window: (usize, usize),
    /// Levels 1..n's kept texel-row ranges, the first `n − 1` entries
    /// used; each counts from that level's grid origin.
    levels: [(usize, usize); cherenkov::CaptureLevels::MAX as usize],
}

/// The rows capture `item` covers when its members' samples are read
/// over the device rows `need` of a surface `w × h`, `None` when those
/// rows sample none of it.
///
/// `need` is the surface band, widened for a top-level capture by the
/// window of every later top-level capture this band runs that reads
/// the rows this group's members draw ([`top_captures`]). The device
/// rows are the union's rows within the capture's reach of `need`. The
/// item list's last capture, when its members displace their reads,
/// keeps only the rows its members' taps reach ([`sample_rows`]); any
/// other capture keeps every device row. A 1:1 capture keeps
/// exactly the sampled device rows, and its window is them `± apron`. A reduced capture keeps the texel rows the
/// sampled rows' bilinear taps at `(y + ½)·s − ½` reach, plus
/// [`SAMPLE_MARGIN`], within the region; its window is the device rows
/// under those texels `± apron` texels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "rows are bounded by the surface height and clamped before the conversions"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn capture_rows(
    level: fearless_simd::Level,
    item: &CaptureItem,
    items: &[Item],
    need: (usize, usize),
    (width, h): (usize, usize),
    meter: Option<&FrameMeter>,
) -> Option<CaptureRows> {
    let (mut k0, mut k1) = kept_rows(&item.union, item.reach, need, h);
    let device = (k0, k1);
    if item.displaced
        && items.iter().rev().find_map(|item| match item {
            Item::Capture(capture) => Some(capture.group),
            _ => None,
        }) == Some(item.group)
    {
        let sampled = sample_rows_at(
            level,
            items,
            0..items.len(),
            item.group,
            need,
            (width, h),
            meter,
        );
        k0 = k0.max(sampled.0);
        k1 = k1.min(sampled.1);
    }
    if k0 >= k1 {
        return None;
    }
    if item.scale.is_full() && item.levels == 1 {
        return Some(CaptureRows {
            device,
            kept: (k0, k1),
            window: (k0.saturating_sub(item.apron), k1.saturating_add(item.apron)),
            levels: [(0, 0); cherenkov::CaptureLevels::MAX as usize],
        });
    }
    let s = f64::from(item.scale.get());
    let (ty0, ty1) = (
        usize::try_from(item.region.y0).unwrap_or(0),
        usize::try_from(item.region.y1).unwrap_or(0),
    );
    let first = (k0 as f64 + 0.5).mul_add(s, -0.5).floor().max(0.0) as usize;
    let last = (k1 as f64 - 0.5).mul_add(s, -0.5).floor().max(0.0) as usize + 2;
    let mut kept = (
        first.saturating_sub(SAMPLE_MARGIN).max(ty0),
        (last + SAMPLE_MARGIN).min(ty1),
    );
    let mut levels = [(0usize, 0usize); cherenkov::CaptureLevels::MAX as usize];
    if item.levels > 1 {
        // Level `k`'s tap range: the sampled device rows read level-k
        // texels `floor((d ± ½)·s/2^k − ½)` through `+1`, clamped to the
        // level's spec rows — the region's `y0` is 2^k-aligned, so the
        // level-k grid runs `ty0 / 2^k .. ⌈ty1 / 2^k⌉` in absolute
        // level-k rows.
        for (k, slot) in levels.iter_mut().enumerate().take(item.levels as usize - 1) {
            let k = k as u64 + 1;
            let d = (1u64 << k) as f64;
            let (gy0, gy1) = (ty0 >> k, ty1.div_ceil(1 << k));
            let first = ((k0 as f64 + 0.5) * s / d - 0.5).floor().max(0.0) as usize;
            let last = ((k1 as f64 - 0.5) * s / d - 0.5).floor().max(0.0) as usize + 2;
            *slot = (first.clamp(gy0, gy1), last.min(gy1));
        }
        // Level-k texel `r` reads level `k−1` texels `{2r, 2r+1}` — or
        // `2r − 2 ..= 2r + 3` of a Gaussian pyramid, clamped to the
        // region's rows — each level's kept rows must cover the deeper
        // level's parents, folding down into the level-0 window the
        // capture keeps.
        let (before, after) = match item.pyramid {
            cherenkov::CapturePyramid::Box => (0, 0),
            cherenkov::CapturePyramid::Gaussian => (2, 2),
        };
        for k in (1..item.levels as usize).rev() {
            let (r0, r1) = levels[k - 1];
            if r0 >= r1 {
                continue;
            }
            let (lo, hi) = (
                (2 * r0).saturating_sub(before).max(ty0 >> (k - 1)),
                (2 * r1 + after).min(ty1.div_ceil(1 << (k - 1))),
            );
            if k == 1 {
                kept = (kept.0.min(lo), kept.1.max(hi));
            } else {
                levels[k - 2].0 = levels[k - 2].0.min(lo);
                levels[k - 2].1 = levels[k - 2].1.max(hi);
            }
        }
    }
    if kept.0 >= kept.1 {
        return None;
    }
    let (w0, w1) = (
        kept.0.saturating_sub(item.apron),
        kept.1.saturating_add(item.apron),
    );
    Some(CaptureRows {
        device,
        kept,
        window: (
            (w0 as f64 / s).floor() as usize,
            (w1 as f64 / s).ceil() as usize,
        ),
        levels,
    })
}

/// Device rows touched by a group's actual member samples. The recursive
/// walk carries each enclosing filter's expanded draw window. Displaced
/// reads use the same field and coordinate evaluation as compositing;
/// plain reads need only their draw-row interval.
/// `sample_rows` exactly once per dispatched CPU level, like [`run_at`].
#[inline(never)]
fn sample_rows_at(
    level: fearless_simd::Level,
    items: &[Item],
    range: Range<usize>,
    group: u64,
    band: (usize, usize),
    (w, h): (usize, usize),
    meter: Option<&FrameMeter>,
) -> (usize, usize) {
    cherenkov_simd::dispatch!(level, _simd => {
        sample_rows(level, items, range, group, band, (w, h), meter)
    })
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "sample coordinates are finite and clamped to surface rows"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn sample_rows(
    level: fearless_simd::Level,
    items: &[Item],
    range: Range<usize>,
    group: u64,
    band: (usize, usize),
    (w, h): (usize, usize),
    meter: Option<&FrameMeter>,
) -> (usize, usize) {
    let mut rows = (h, 0);
    let mut clips = ClipScratch::default();
    let mut compiler = Compiler::default();
    let mut charged = 0;
    let mut i = range.start;
    while i < range.end {
        match &items[i] {
            Item::PushFilter { end, apron, .. } => {
                let end = *end as usize;
                let nested = sample_rows_at(
                    level,
                    items,
                    i + 1..end,
                    group,
                    (band.0.saturating_sub(*apron), (band.1 + apron).min(h)),
                    (w, h),
                    meter,
                );
                rows = (rows.0.min(nested.0), rows.1.max(nested.1));
                i = end;
            }
            #[cfg(feature = "shaders")]
            Item::PushContentEffect { end, apron, .. } => {
                let (end, apron) = (*end as usize, *apron);
                let sub = (band.0.saturating_sub(apron), (band.1 + apron).min(h));
                let nested = sample_rows_at(level, items, i + 1..end, group, sub, (w, h), meter);
                rows = (rows.0.min(nested.0), rows.1.max(nested.1));
                i = end;
            }
            Item::Sample {
                group: sampled,
                bounds,
                clip,
                effect,
                union,
                ..
            } if *sampled == group => {
                let first = (bounds.y0.max(0) as usize).max(band.0);
                let last = (bounds.y1.max(0) as usize).min(band.1);
                if first < last {
                    if let SampleEffect::Sdf(SdfEffect {
                        kind: SdfKind::Refraction { depth, strength },
                        ..
                    }) = effect
                    {
                        let x0 = (bounds.x0.max(0) as usize).min(w);
                        let x1 = (bounds.x1.max(0) as usize).min(w);
                        let clip = clips.prepare(
                            clip.as_ref(),
                            first..last,
                            w,
                            &mut compiler,
                            meter.map(|m| (&mut charged, m)),
                        );
                        for py in first..last {
                            for px in x0..x1 {
                                if clip_cov(clip, w, px, py) <= 0.0 {
                                    continue;
                                }
                                let (field, coverage) =
                                    sample_field(effect, union.as_ref(), px, py);
                                if coverage <= 0.0 {
                                    continue;
                                }
                                let (_, qy) = refracted(field, *depth, *strength, px, py);
                                let first = ((qy - 0.5).floor().max(0.0) as usize).min(h - 1);
                                rows.0 = rows.0.min(first);
                                rows.1 = rows.1.max(first.saturating_add(2).min(h));
                            }
                        }
                    } else {
                        // A shader's reads land anywhere within its reach,
                        // plus the bilinear tap's next row.
                        #[cfg(feature = "shaders")]
                        let reach = match effect {
                            SampleEffect::Shader(shader) => shader.reach.ceil() as usize + 1,
                            _ => 0,
                        };
                        #[cfg(not(feature = "shaders"))]
                        let reach = 0;
                        rows = (
                            rows.0.min(first.saturating_sub(reach)),
                            rows.1.max((last + reach).min(h)),
                        );
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(meter) = meter {
        meter.query_live.fetch_sub(charged, Ordering::Relaxed);
        meter.clip_live.fetch_sub(charged, Ordering::Relaxed);
    }
    rows
}

/// This band's captures by backdrop group id.
type Captures = FxHashMap<u64, Capture>;

/// The rows of each top-level capture item this band serves, by item
/// index, in item order (see [`top_captures`]).
type TopCaptures = Vec<(usize, Option<CaptureRows>)>;

/// Per-band state shared across the recursive `run` calls.
struct FrameCtx<'a> {
    /// The dispatched CPU level; each recursive `run` re-dispatches under it.
    level: fearless_simd::Level,
    /// The surface band rows `[y0, y1)` this run derives from.
    surface: (usize, usize),
    /// The surface height.
    h: usize,
    /// The band's captured backdrops.
    captures: &'a mut Captures,
    /// The band's top-level capture rows; captures inside filter scopes
    /// are planned against the surface band by the scope's own run.
    top: &'a [(usize, Option<CaptureRows>)],
    /// The frame's transient-memory meter for expanded-window query
    /// scratch.
    meter: Option<&'a FrameMeter>,
}

/// Charges `bytes` of freshly grown query-scratch capacity to the
/// frame's live total and raises its peak. Called only on allocation
/// transitions — a pooled selection keeps its charge until its
/// scratch is dropped at the call's end.
fn sel_alloc(bytes: u64, meter: Option<&FrameMeter>) {
    if let Some(m) = meter {
        let live = m
            .query_live
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed)
            + bytes;
        m.query_peak
            .fetch_max(live, std::sync::atomic::Ordering::Relaxed);
        m.peak
            .fetch_max(m.index_bytes + live, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Meter {
    /// Resets the per-band peak around the caller's live buffers (the
    /// output band buffer is held across `shade` on streamed targets).
    const fn reset(&mut self) {
        self.base = self.live;
        self.peak = self.live;
        self.captured = false;
    }

    const fn take(&mut self, len: usize) {
        self.live += len;
        self.peak = if self.peak < self.live {
            self.live
        } else {
            self.peak
        };
    }

    const fn give(&mut self, len: usize) {
        self.live -= len;
    }

    /// The capture-attributable peak: live pixels above the caller's
    /// baseline at the band's fullest point.
    const fn delta_peak(&self) -> usize {
        self.peak - self.base
    }
}

impl Scratch {
    /// An empty working set; buffers grow to band size on first use.
    pub fn new() -> Self {
        Self {
            coverage: Compiler::default(),
            stack: Vec::new(),
            buffers: Buffers {
                free: Vec::new(),
                coverage: Vec::new(),
                clips: Vec::new(),
                clip_charge: 0,
                meter: Meter::default(),
                sel_items: Vec::new(),
                sel_charge: Vec::new(),
                sel_items_charge: 0,
                poly_raw: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
                poly_cov: Vec::new(),
                glyph_lut: None,
                #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
                cov_band: None,
            },
            captures: Captures::default(),
        }
    }

    /// Ensures the coverage compiler can hold `width` columns and `edges`
    /// verticals for the upcoming pass.
    fn prepare(&mut self, width: usize, edges: Option<usize>) {
        if let Some(edges) = edges {
            self.coverage.reserve(width, edges, BAND_H);
        }
    }

    /// Releases per-pass query/clip meter charges and drops transient excess
    /// filter/capture buffers while keeping one band-sized pixel buffer warm.
    fn finish_pass(&mut self, meter: Option<&FrameMeter>, max_band_pixels: usize) {
        self.captures.clear();
        self.stack.clear();
        // Keep at most one standard band buffer warm across frames; drop any
        // larger filter-window or extra isolation buffers.
        self.buffers
            .free
            .retain(|v| v.capacity() <= max_band_pixels * 2);
        self.buffers.free.truncate(1);
        self.buffers.coverage.clear();
        self.buffers.clips = Vec::new();
        self.buffers.sel_items = Vec::new();
        if let Some(m) = meter {
            let bytes = (self.buffers.sel_items_charge
                + self.buffers.sel_charge.iter().sum::<usize>() * size_of::<usize>())
                as u64
                + self.buffers.clip_charge;
            if bytes > 0 {
                m.query_live
                    .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
            }
            if self.buffers.clip_charge > 0 {
                m.clip_live
                    .fetch_sub(self.buffers.clip_charge, Ordering::Relaxed);
            }
        }
        self.buffers.sel_charge = Vec::new();
        self.buffers.sel_items_charge = 0;
        self.buffers.clip_charge = 0;
        self.buffers.meter = Meter::default();
    }
}

impl Buffers {
    /// A zeroed colour buffer of `len` pixels, reused where possible.
    fn take_color(&mut self, len: usize) -> Vec<[f32; 4]> {
        let mut buf = self.free.pop().unwrap_or_default();
        buf.clear();
        buf.resize(len, [0.0; 4]);
        self.meter.take(len);
        buf
    }

    /// A colour buffer of `len` pixels whose contents will be overwritten
    /// before reading. Reuses existing initialized pixels without zeroing.
    fn take_color_dirty(&mut self, len: usize) -> Vec<[f32; 4]> {
        let mut buf = self.free.pop().unwrap_or_default();
        if buf.len() < len {
            buf.resize(len, [0.0; 4]);
        } else {
            buf.truncate(len);
        }
        self.meter.take(len);
        buf
    }

    /// Returns a colour buffer to the freelist.
    fn give_color(&mut self, buf: Vec<[f32; 4]>) {
        self.meter.give(buf.len());
        self.free.push(buf);
    }

    fn take_coverage(&mut self, width: usize, edges: usize, height: usize) -> Compiler {
        let mut compiler = self.coverage.pop().unwrap_or_default();
        compiler.reserve(width, edges, height);
        compiler
    }

    fn give_coverage(&mut self, buf: Compiler) {
        self.coverage.push(buf);
    }

    /// The `depth` slot's item-selection buffer, cleared for reuse.
    /// Charges growth of the retained bookkeeping heap — the slot Vec
    /// and the charge table — to `meter`.
    fn take_sel_items(&mut self, depth: usize, meter: Option<&FrameMeter>) -> SelectionBuffer {
        if self.sel_items.len() <= depth {
            self.sel_items
                .resize_with(depth + 1, SelectionBuffer::default);
            self.sel_charge.resize(depth + 1, 0);
            let book = self.sel_items.capacity() * size_of::<SelectionBuffer>()
                + self.sel_charge.capacity() * size_of::<usize>();
            if book > self.sel_items_charge {
                sel_alloc((book - self.sel_items_charge) as u64, meter);
                self.sel_items_charge = book;
            }
        }
        let mut buf = std::mem::take(&mut self.sel_items[depth]);
        buf.clear();
        buf
    }

    /// Charges `buf`'s capacity growth on the `depth` slot to `meter`.
    /// Called right after the query fills `buf`, while the selection is
    /// live — before the recursive run or draw consumes it.
    fn charge_sel_items(
        &mut self,
        depth: usize,
        buf: &SelectionBuffer,
        meter: Option<&FrameMeter>,
    ) {
        let charged = &mut self.sel_charge[depth];
        if buf.capacity() > *charged {
            sel_alloc(
                ((buf.capacity() - *charged) * size_of::<usize>()) as u64,
                meter,
            );
            *charged = buf.capacity();
        }
    }

    /// Returns a selection to its slot: restores ownership only; the
    /// charge was taken when the buffer filled.
    fn give_sel_items(&mut self, depth: usize, buf: SelectionBuffer) {
        self.sel_items[depth] = buf;
    }
}

/// A directed edge in device space.
#[derive(Clone, Copy, Debug)]
pub struct Edge {
    /// Start point.
    pub x0: f32,
    /// Start point.
    pub y0: f32,
    /// End point.
    pub x1: f32,
    /// End point.
    pub y1: f32,
}

impl From<Edge> for (f32, f32, f32, f32) {
    fn from(e: Edge) -> Self {
        (e.x0, e.y0, e.x1, e.y1)
    }
}

/// `exp(-x²/2σ²) / (σ√2π)`.
#[expect(clippy::excessive_precision, reason = "sqrt(2π) to f32 accuracy")]
fn gaussian(x: f32, sigma: f32) -> f32 {
    (-(x * x) / (2.0 * sigma * sigma)).exp() / (2.506_628_274_6 * sigma)
}

/// Horizontal inset of a circular corner of radius `r` at distance `dy`
/// past the start of the corner (`dy <= 0` is the straight edge).
#[expect(clippy::suboptimal_flops, reason = "the reference formula verbatim")]
fn corner_inset(r: f32, dy: f32) -> f32 {
    if dy <= 0.0 || r <= 0.0 {
        return 0.0;
    }
    let dd = dy.min(r);
    r - (r * r - dd * dd).max(0.0).sqrt()
}

/// Composites a run of shadow rows (rows with the same x intervals) into `dst`
/// (`[f32; 4]` or `[half::f16; 4]`): the edge columns, whose x integrals do not
/// saturate, evaluate each interval once per four pixels for every row of the
/// run; the interior columns between them take each row's weight sum. Pixels
/// inside `occluder` (`(oy0, oy1, ox0, ox1)` in band-local rows and surface
/// columns) are overwritten by a later opaque item in the same band and skipped.
#[expect(
    clippy::too_many_arguments,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::suboptimal_flops,
    clippy::too_many_lines,
    clippy::inline_always,
    reason = "pixel indices fit f32; vectorized edge and interior loops share context under dispatched SIMD level and avoid libm fmaf"
)]
#[inline(always)]
fn shadow_run_target<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    y0: usize,
    cx: f32,
    inv_sqrt2_sigma: f32,
    margin: f32,
    clip_mask: Option<ClipCoverage<'_>>,
    stored: &[f32; 4],
    (cx_lo, cx_hi): (usize, usize),
    occluder: Option<(usize, usize, usize, usize)>,
    bg_color: Option<[f32; 4]>,
    run: &shadow::Run,
    integrals: &mut shadow::Integrals<S>,
) {
    // Interior columns: `px >= xlm + margin` saturates every
    // `erf((xl-px)*is)` at -1 and `px <= xrm - margin` saturates every
    // `erf((xr-px)*is)` at +1, so `cov = s` for all of them.
    let x_in_lo = usize::try_from((cx + run.xlm + margin - 0.5).ceil() as i32)
        .unwrap_or(0)
        .clamp(cx_lo, cx_hi);
    let x_in_hi = usize::try_from((cx + run.xrm - margin + 0.5).floor() as i32 + 1)
        .unwrap_or(0)
        .clamp(x_in_lo, cx_hi);
    let packed = P::pack_stored(*stored);
    let stored_vec = f32x4::load_array(simd, *stored);
    let sa = stored[3];
    let inv_a = simd.splat_f32x4(1.0 - sa);
    let run_y0 = run.first();
    let run_y1 = run_y0 + run.len();
    let full_occ_x = occluder.and_then(|(oy0, oy1, ox0, ox1)| {
        (run_y0 >= oy0 && run_y1 <= oy1 && ox0 < ox1).then_some((ox0, ox1))
    });
    let edge_ranges = if let Some((ox0, ox1)) = full_occ_x {
        [
            (cx_lo, x_in_lo.min(ox0)),
            (x_in_hi.max(ox1).min(cx_hi), cx_hi),
        ]
    } else {
        [(cx_lo, x_in_lo), (x_in_hi, cx_hi)]
    };
    for (from, to) in edge_ranges {
        let mut x = from;
        while x < to {
            // One pixel centre per lane, each `(x as f32 + 0.5) - cx`; a
            // 1–3-lane tail pads with the first lane's centre and its
            // outputs are never read.
            let lanes = (to - x).min(4);
            let mut centres = [(x as f32 + 0.5) - cx; 4];
            for (j, c) in centres.iter_mut().enumerate().take(lanes) {
                *c = (x + j) as f32 + 0.5 - cx;
            }
            // The same saturation per group: columns at least `margin`
            // inside every right (left) edge skip the right (left) `erf`.
            let sides = match (
                centres[0] < run.xlm + margin,
                centres[lanes - 1] > run.xrm - margin,
            ) {
                (true, false) => shadow::Sides::Left,
                (false, true) => shadow::Sides::Right,
                _ => shadow::Sides::Both,
            };
            run.integrals4(
                simd,
                f32x4::load_array(simd, centres),
                inv_sqrt2_sigma,
                sides,
                integrals,
            );
            if clip_mask.is_none() {
                let zero = f32x4::splat(simd, 0.0);
                let one = f32x4::splat(simd, 1.0);
                for (i, (y, _)) in run.rows().enumerate() {
                    if let Some((oy0, oy1, ox0, ox1)) = occluder
                        && y >= oy0
                        && y < oy1
                        && x >= ox0
                        && x + lanes <= ox1
                    {
                        continue;
                    }
                    let cov4 = run.coverage4(simd, i, integrals).max(zero).min(one);
                    let row = &mut dst[y * w + x..y * w + x + lanes];
                    if lanes == 4 {
                        let chunk: &mut [P; 4] = row.try_into().expect("4-pixel shadow chunk");
                        P::blend_four(simd, chunk, packed, stored, stored_vec, sa, false, cov4);
                    } else {
                        let lane_cov = cov4.to_array();
                        for j in 0..lanes {
                            let c = lane_cov[j];
                            if c > 0.0 {
                                row[j].blend_one(simd, packed, stored, stored_vec, sa, false, c);
                            }
                        }
                    }
                }
            } else {
                for (i, (y, _)) in run.rows().enumerate() {
                    for (j, cov) in run
                        .coverage4(simd, i, integrals)
                        .to_array()
                        .into_iter()
                        .enumerate()
                        .take(lanes)
                    {
                        if cov <= 0.0 {
                            continue;
                        }
                        let px = x + j;
                        let cc = clip_cov(clip_mask, w, px, y0 + y);
                        if cc <= 0.0 {
                            continue;
                        }
                        let c = cov.min(1.0) * cc;
                        dst[y * w + px].blend_one(simd, packed, stored, stored_vec, sa, false, c);
                    }
                }
            }
            x += 4;
        }
    }
    if x_in_lo >= x_in_hi {
        return;
    }
    if clip_mask.is_none() {
        let bg_vec = bg_color.map(|b| f32x4::load_array(simd, b));
        let fill_interior = |slice: &mut [P], cov: f32| {
            if let Some(bg_v) = bg_vec {
                let inv = simd.splat_f32x4(1.0 - sa * cov);
                let blended = simd
                    .add_f32x4(
                        simd.mul_f32x4(stored_vec, simd.splat_f32x4(cov)),
                        simd.mul_f32x4(bg_v, inv),
                    )
                    .to_array();
                let blended_packed = P::pack_stored(blended);
                let blended_vec = f32x4::load_array(simd, blended);
                P::fill_full_span(
                    simd,
                    slice,
                    blended_packed,
                    &blended,
                    blended_vec,
                    true,
                    0.0,
                    inv_a,
                );
            } else {
                P::composite_uniform(
                    simd, slice, cov, packed, stored, stored_vec, sa, false, inv_a,
                );
            }
        };
        for (y, s) in run.rows() {
            let cov = s.clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let row_off = y * w;
            if let Some((oy0, oy1, ox0, ox1)) = occluder
                && y >= oy0
                && y < oy1
                && ox0 < ox1
            {
                let l_hi = x_in_hi.min(ox0);
                if x_in_lo < l_hi {
                    fill_interior(&mut dst[row_off + x_in_lo..row_off + l_hi], cov);
                }
                let r_lo = x_in_lo.max(ox1);
                if r_lo < x_in_hi {
                    fill_interior(&mut dst[row_off + r_lo..row_off + x_in_hi], cov);
                }
            } else {
                fill_interior(&mut dst[row_off + x_in_lo..row_off + x_in_hi], cov);
            }
        }
    } else {
        for (y, s) in run.rows() {
            let cov = s.clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            for x in x_in_lo..x_in_hi {
                let cc = clip_cov(clip_mask, w, x, y0 + y);
                if cc <= 0.0 {
                    continue;
                }
                dst[y * w + x].blend_one(simd, packed, stored, stored_vec, sa, false, cov * cc);
            }
        }
    }
}

/// Evaluates and composites an analytic rounded-box Gaussian shadow into `dst`
/// (`[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::suboptimal_flops,
    clippy::inline_always,
    reason = "shadow quadrature shares context across corner and straight runs under dispatched SIMD level and avoids libm fmaf on baseline x86_64"
)]
#[inline(always)]
fn shade_shadow_rows<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    rbox: &[f32; 4],
    radii: &[f32; 4],
    sigma_eff: f32,
    color: &[f32; 4],
    space: cherenkov::BlendSpace,
    bbox: IRect,
    clip: Option<ClipCoverage<'_>>,
    occluder: Option<(usize, usize, usize, usize)>,
    bg_color: Option<[f32; 4]>,
) {
    let bh = dst.len() / w;
    let (mut y_lo, mut y_hi) = (
        usize::try_from(bbox.y0)
            .unwrap_or(0)
            .saturating_sub(band_y0)
            .min(bh),
        usize::try_from(bbox.y1)
            .unwrap_or(0)
            .saturating_sub(band_y0)
            .min(bh),
    );
    let (x_lo, x_hi) = (
        usize::try_from(bbox.x0).unwrap_or(0).min(w),
        usize::try_from(bbox.x1).unwrap_or(0).min(w),
    );
    let (cx_lo, cx_hi, clip_mask) = match clip {
        Some(ClipCoverage::Rect(r)) => {
            y_lo = y_lo.max(usize::try_from(r.y0).unwrap_or(0).saturating_sub(band_y0));
            y_hi = y_hi.min(usize::try_from(r.y1).unwrap_or(0).saturating_sub(band_y0));
            (
                usize::try_from(r.x0).unwrap_or(0).clamp(x_lo, x_hi),
                usize::try_from(r.x1).unwrap_or(0).clamp(x_lo, x_hi),
                None,
            )
        }
        Some(mask @ ClipCoverage::Samples { .. }) => (x_lo, x_hi, Some(mask)),
        None => (x_lo, x_hi, None),
    };
    if y_lo >= y_hi || (cx_lo >= cx_hi && clip_mask.is_none()) {
        return;
    }
    let (cx, cy) = (rbox[0], rbox[1]);
    let half = [rbox[2], rbox[3]];
    let sigma = sigma_eff;
    let inv_sqrt2_sigma = 1.0 / (sigma * std::f32::consts::SQRT_2);
    let rmax = radii.iter().copied().fold(0.0_f32, f32::max);
    let band = (half[1] - rmax).max(0.0);
    let margin = 4.0 * sigma * std::f32::consts::SQRT_2;
    // When a corner band's full height `rmax` fits within `4σ`, integrating the
    // 8-node Gauss-Legendre rule over the fixed corner band `[-hy, -band]` /
    // `[band, hy]` yields identical x-intervals across every row touching that
    // corner band so `shadow::Run` reuses `erf4` across the entire band.
    let fixed_corners = rmax > 0.0 && rmax <= 4.0 * sigma;
    let mut top_fixed = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 2 * shadow::GL8.len()];
    let mut bot_fixed = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 2 * shadow::GL8.len()];
    if fixed_corners {
        let hw = 0.5 * (half[1] - band);
        for (dst_arr, mid, rl, rr) in [
            (
                &mut top_fixed,
                -f32::midpoint(half[1], band),
                radii[0],
                radii[1],
            ),
            (
                &mut bot_fixed,
                f32::midpoint(half[1], band),
                radii[3],
                radii[2],
            ),
        ] {
            let mut k = 0;
            for (node, w_gl) in shadow::GL8 {
                for sign in [-1.0_f32, 1.0] {
                    let yi = mid + sign * hw * node;
                    let ay = yi.abs();
                    let left = -half[0] + corner_inset(rl, ay - (half[1] - rl));
                    let right = half[0] - corner_inset(rr, ay - (half[1] - rr));
                    dst_arr[k] = (yi, left, right, w_gl * hw);
                    k += 1;
                }
            }
        }
    }
    let mut samples = [shadow::Sample::default(); shadow::MAX_SAMPLES];
    let mut run = shadow::Run::new();
    let mut integrals = shadow::Integrals::new();
    simd.vectorize(
        #[inline(always)]
        || {
            let stored = member(simd, *color, space);
            for y in y_lo..y_hi {
                let py = (band_y0 + y) as f32 + 0.5 - cy;
                let lo = (py - 3.0 * sigma).max(-half[1]);
                let hi = (py + 3.0 * sigma).min(half[1]);
                if hi <= lo {
                    continue;
                }
                let mut n = 0_usize;
                let mut s = 0.0_f32;
                let (mut xlm, mut xrm) = (f32::MIN, f32::MAX);
                let ya = lo.max(-band);
                let yb = hi.min(band);
                if yb > ya {
                    let ends = erf4(
                        simd,
                        f32x4::load_array(
                            simd,
                            [
                                (yb - py) * inv_sqrt2_sigma,
                                (ya - py) * inv_sqrt2_sigma,
                                0.0,
                                0.0,
                            ],
                        ),
                    )
                    .to_array();
                    samples[n] = shadow::Sample {
                        left: -half[0],
                        right: half[0],
                        weight: 0.5 * (ends[0] - ends[1]),
                    };
                    (xlm, xrm) = (-half[0], half[0]);
                    s += samples[n].weight;
                    n += 1;
                }
                if fixed_corners {
                    if hi.min(-band) > lo {
                        for &(yi, left, right, w_hw) in &top_fixed {
                            let weight = w_hw * gaussian(yi - py, sigma);
                            samples[n] = shadow::Sample {
                                left,
                                right,
                                weight,
                            };
                            xlm = xlm.max(left);
                            xrm = xrm.min(right);
                            s += weight;
                            n += 1;
                        }
                    }
                    if hi > lo.max(band) {
                        for &(yi, left, right, w_hw) in &bot_fixed {
                            let weight = w_hw * gaussian(yi - py, sigma);
                            samples[n] = shadow::Sample {
                                left,
                                right,
                                weight,
                            };
                            xlm = xlm.max(left);
                            xrm = xrm.min(right);
                            s += weight;
                            n += 1;
                        }
                    }
                } else {
                    for (a, b, rl, rr) in [
                        (lo, hi.min(-band), radii[0], radii[1]),
                        (lo.max(band), hi, radii[3], radii[2]),
                    ] {
                        if b <= a {
                            continue;
                        }
                        let mid = a.midpoint(b);
                        let hw = 0.5 * (b - a);
                        for (node, w_gl) in shadow::GL8 {
                            for sign in [-1.0_f32, 1.0] {
                                let yi = mid + sign * hw * node;
                                let ay = yi.abs();
                                samples[n] = shadow::Sample {
                                    left: -half[0] + corner_inset(rl, ay - (half[1] - rl)),
                                    right: half[0] - corner_inset(rr, ay - (half[1] - rr)),
                                    weight: w_gl * hw * gaussian(yi - py, sigma),
                                };
                                xlm = xlm.max(samples[n].left);
                                xrm = xrm.min(samples[n].right);
                                s += samples[n].weight;
                                n += 1;
                            }
                        }
                    }
                }
                if n == 0 || s <= 0.0 {
                    continue;
                }
                if !run.continues(y, &samples[..n]) {
                    if !run.is_empty() {
                        shadow_run_target(
                            simd,
                            dst,
                            w,
                            band_y0,
                            cx,
                            inv_sqrt2_sigma,
                            margin,
                            clip_mask,
                            &stored,
                            (cx_lo, cx_hi),
                            occluder,
                            bg_color,
                            &run,
                            &mut integrals,
                        );
                    }
                    run.start(y, &samples[..n], xlm, xrm);
                }
                run.push(s, &samples[..n]);
            }
            if !run.is_empty() {
                shadow_run_target(
                    simd,
                    dst,
                    w,
                    band_y0,
                    cx,
                    inv_sqrt2_sigma,
                    margin,
                    clip_mask,
                    &stored,
                    (cx_lo, cx_hi),
                    occluder,
                    bg_color,
                    &run,
                    &mut integrals,
                );
            }
        },
    );
}

/// Charge new clip storage to both query diagnostics and the public peak.
fn clip_alloc(bytes: u64, meter: Option<&FrameMeter>) {
    sel_alloc(bytes, meter);
    if let Some(meter) = meter {
        let live = meter.clip_live.fetch_add(bytes, Ordering::Relaxed) + bytes;
        meter.clip_peak.fetch_max(live, Ordering::Relaxed);
    }
}

/// Coverage borrowed from one raster window, never retained by the scene.
#[derive(Clone, Copy, Debug)]
pub enum ClipCoverage<'a> {
    /// Integer clip, without a raster allocation.
    Rect(IRect),
    /// Exact-area coverage of the current row window.
    Samples {
        /// Row-major coverage at the surface width.
        cells: &'a [f32],
        /// Device row represented by the first sample row.
        top: usize,
    },
}

/// Reused by a worker across items and bands; one slot per recursive window.
#[derive(Default)]
struct ClipScratch {
    cells: Vec<f32>,
    previous: Option<ClipRef>,
    rows: Range<usize>,
    width: usize,
}

impl ClipScratch {
    fn prepare<'a>(
        &'a mut self,
        clip: Option<&ClipRef>,
        rows: Range<usize>,
        width: usize,
        compiler: &mut Compiler,
        meter: Option<(&mut u64, &FrameMeter)>,
    ) -> Option<ClipCoverage<'a>> {
        let clip = clip?;
        match clip.as_ref() {
            ClipMask::Rect(rect) => Some(ClipCoverage::Rect(*rect)),
            ClipMask::Geometry { boundary, .. } => {
                if self.width != width
                    || self.rows != rows
                    || !self
                        .previous
                        .as_ref()
                        .is_some_and(|old| std::sync::Arc::ptr_eq(old, clip))
                {
                    let before =
                        compiler.heap_bytes() + (self.cells.capacity() * size_of::<f32>()) as u64;
                    self.cells.resize(width * rows.len(), 0.0);
                    self.cells.fill(0.0);
                    compiler.prepare(
                        boundary,
                        super::tiles::Fixed::default(),
                        rows.clone(),
                        width,
                    );
                    compiler.rows(rows.len(), |y, range, run| {
                        for (i, x) in range.enumerate() {
                            self.cells[y * width + x] = run.at(i);
                        }
                    });
                    if let Some((charged, meter)) = meter {
                        let bytes = compiler.heap_bytes()
                            + (self.cells.capacity() * size_of::<f32>()) as u64
                            - before;
                        clip_alloc(bytes, Some(meter));
                        *charged += bytes;
                    }
                    self.previous = Some(clip.clone());
                    self.rows = rows;
                    self.width = width;
                }
                Some(ClipCoverage::Samples {
                    cells: &self.cells,
                    top: self.rows.start,
                })
            }
        }
    }
}

/// The clip coverage of one device pixel in a prepared row window.
#[expect(
    clippy::cast_sign_loss,
    reason = "clip rect edges are clamped non-negative before indexing"
)]
fn clip_cov(clip: Option<ClipCoverage<'_>>, w: usize, px: usize, py: usize) -> f32 {
    match clip {
        None => 1.0,
        Some(ClipCoverage::Rect(r)) => f32::from(
            px >= r.x0.max(0) as usize
                && px < r.x1.max(0) as usize
                && py >= r.y0.max(0) as usize
                && py < r.y1.max(0) as usize,
        ),
        Some(ClipCoverage::Samples { cells, top }) => cells[(py - top) * w + px],
    }
}

/// The buffer at the top of the isolation stack — or the band's
/// framebuffer slice when the stack is empty — and the space its pixels
/// are stored in.
fn top<'a>(
    fb: &'a mut [[f32; 4]],
    fb_space: cherenkov::BlendSpace,
    stack: &'a mut [Plane],
) -> (&'a mut [[f32; 4]], cherenkov::BlendSpace) {
    stack.last_mut().map_or((fb, fb_space), |plane| {
        (plane.buf.as_mut_slice(), plane.space)
    })
}

/// `src_over` composite of premultiplied `src` onto `dst`.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn src_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let inv = 1.0 - src[3];
    [
        src[0].mul_add(1.0, dst[0] * inv),
        src[1].mul_add(1.0, dst[1] * inv),
        src[2].mul_add(1.0, dst[2] * inv),
        src[3].mul_add(1.0, dst[3] * inv),
    ]
}

/// A 3×4 premultiplied colour matrix on `s` (filtrate `ColorMatrix`
/// layout): `dot(row, s)` per channel, alpha passes through.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn color_matrix(m: &[f32; 12], s: [f32; 4]) -> [f32; 4] {
    [
        s[0].mul_add(m[0], s[1].mul_add(m[1], s[2].mul_add(m[2], s[3] * m[3]))),
        s[0].mul_add(m[4], s[1].mul_add(m[5], s[2].mul_add(m[6], s[3] * m[7]))),
        s[0].mul_add(m[8], s[1].mul_add(m[9], s[2].mul_add(m[10], s[3] * m[11]))),
        s[3],
    ]
}

/// Evaluates an [`SdfEffect`] at pixel centre `(px + 0.5, py + 0.5)`
/// given the field's signed distance `d` and unit outward normal
/// `(nx, ny)` there: `Refraction` displaced-bilinear reads the capture,
/// `Rim` adds the highlight to the sampled colour (alpha unchanged —
/// gaining alpha would cancel under src-over).
#[expect(
    clippy::cast_precision_loss,
    reason = "pixels stay well below f32's integer bound"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn sdf_sample<S: Simd>(
    simd: S,
    capture: &Capture,
    sdf: &SdfEffect,
    (d, nx, ny): (f32, f32, f32),
    px: usize,
    py: usize,
    crow: usize,
) -> [f32; 4] {
    match sdf.kind {
        SdfKind::Refraction { depth, strength } => {
            let (qx, qy) = refracted((d, nx, ny), depth, strength, px, py);
            capture.read(simd, capture_sample(capture, qx, qy))
        }
        SdfKind::Rim { width, color, gain } => {
            let t = d.mul_add(width.recip(), 1.0).clamp(0.0, 1.0);
            let k = color[3] * gain * t * t;
            let s = capture.read(simd, pixel_sample(capture, px, py, crow));
            [
                color[0].mul_add(k, s[0]),
                color[1].mul_add(k, s[1]),
                color[2].mul_add(k, s[2]),
                s[3],
            ]
        }
        SdfKind::Level {
            depth,
            edge,
            interior,
        } => {
            let t = d.mul_add(depth.recip(), 1.0).clamp(0.0, 1.0);
            let level = (edge - interior).mul_add(t, interior);
            capture.read(
                simd,
                capture_sample_level(capture, px as f32 + 0.5, py as f32 + 0.5, level),
            )
        }
    }
}

/// The refracted read point of pixel `(px, py)` given the field's
/// distance and unit normal there: `SdfKind::Refraction`'s displacement.
#[expect(clippy::cast_precision_loss, reason = "pixel coordinates are small")]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn refracted(
    (d, nx, ny): (f32, f32, f32),
    depth: f32,
    strength: f32,
    px: usize,
    py: usize,
) -> (f32, f32) {
    let t = d.mul_add(depth.recip(), 1.0).clamp(0.0, 1.0);
    (
        (nx * strength * t).mul_add(-t, px as f32 + 0.5),
        (ny * strength * t).mul_add(-t, py as f32 + 0.5),
    )
}

/// One member pixel `c`, in the linear working space, at coverage `cc`
/// blended source-over onto `d` in the group's member space — the canvas
/// converts into it and the result back. `spaces` is `(member, canvas)`.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn member_over<S: Simd>(
    simd: S,
    d: &mut [f32; 4],
    c: [f32; 4],
    cc: f32,
    (member_space, space): (cherenkov::BlendSpace, cherenkov::BlendSpace),
) {
    let src = move_space(
        simd,
        c.map(|v| v * cc),
        cherenkov::BlendSpace::Linear,
        member_space,
    );
    *d = if member_space == space {
        src_over(*d, src)
    } else {
        move_space(
            simd,
            src_over(move_space(simd, *d, space, member_space), src),
            member_space,
            space,
        )
    };
}

/// A backdrop shader member's field at device point `(x, y)`: the
/// distance and unit normal `px.sdf`/`px.normal` read — the union field
/// under a union, the member's own clip otherwise — the composite
/// coverage the field contributes, and the member's own distance
/// `px.own_sdf`.
#[cfg(feature = "shaders")]
fn shader_field(
    own: &BoxClip,
    union: Option<&UnionSample>,
    x: f32,
    y: f32,
) -> ((f32, f32, f32), f32, f32) {
    let mine = box_sdf_at(own, x, y);
    union.map_or((mine, 1.0, mine.0), |u| {
        let (d, nx, ny, w_own, width) = union_field_at(u, x, y);
        let coverage = w_own * (0.5 - (d - u.outer) / width).clamp(0.0, 1.0);
        ((d, nx, ny), coverage, mine.0)
    })
}

/// The capture reads a backdrop shader calls (`render::shader`'s host
/// functions), against one member's capture and field. Capture reads
/// return the linear working space.
#[cfg(feature = "shaders")]
struct BackdropHost<'a, S> {
    simd: S,
    capture: &'a Capture,
    own: &'a BoxClip,
    union: Option<&'a UnionSample>,
}

#[cfg(feature = "shaders")]
impl<S: Simd> cherenkov_shader::lanes::Host for BackdropHost<'_, S> {
    fn call(
        &mut self,
        function: usize,
        args: &[cherenkov_shader::lanes::Lanes],
        out: &mut [cherenkov_shader::lanes::Lanes],
        active: &cherenkov_shader::lanes::Mask,
    ) {
        use crate::render::shader::{
            FIELD, SAMPLE, SAMPLE_LEVEL, SIBLING, SIBLING_COUNT, SIBLING_INDEX,
        };
        let real_union = self.union.filter(|u| u.k > 0.0);
        for (l, &live) in active.iter().enumerate() {
            if !live {
                continue;
            }
            match function {
                SAMPLE => {
                    let v = self.capture.read(
                        self.simd,
                        capture_sample(self.capture, args[0][l], args[1][l]),
                    );
                    for (slot, value) in out.iter_mut().zip(v) {
                        slot[l] = value;
                    }
                }
                SAMPLE_LEVEL => {
                    let v = self.capture.read(
                        self.simd,
                        capture_sample_level(self.capture, args[0][l], args[1][l], args[2][l]),
                    );
                    for (slot, value) in out.iter_mut().zip(v) {
                        slot[l] = value;
                    }
                }
                FIELD => {
                    let (x, y) = (args[0][l], args[1][l]);
                    let v = if let Some(u) = self.union {
                        let (d, nx, ny, w_own, _) = union_field_at(u, x, y);
                        [d, nx, ny, w_own]
                    } else {
                        let (d, nx, ny) = box_sdf_at(self.own, x, y);
                        [d, nx, ny, 1.0]
                    };
                    for (slot, value) in out.iter_mut().zip(v) {
                        slot[l] = value;
                    }
                }
                SIBLING_COUNT => {
                    let count = real_union.map_or(0u32, |u| {
                        u32::try_from(u.members.len()).expect("union member count fits in u32")
                    });
                    out[0][l] = f32::from_bits(count);
                }
                SIBLING_INDEX => {
                    out[0][l] = f32::from_bits(real_union.map_or(0u32, |u| u.ord));
                }
                SIBLING => {
                    let idx = args[0][l].to_bits() as usize;
                    let (qx, qy) = (args[1][l], args[2][l]);
                    let v = if let Some(u) = real_union
                        && let Some(member) = u.members.get(idx)
                    {
                        let (d, nx, ny) = box_sdf_at(&member.clip, qx, qy);
                        let em = member.emission;
                        [d, nx, ny, em[0], em[1], em[2], em[3]]
                    } else {
                        [0.0; 7]
                    };
                    for (slot, value) in out.iter_mut().zip(v) {
                        slot[l] = value;
                    }
                }
                other => unreachable!("the backdrop prelude declares no host function {other}"),
            }
        }
    }

    fn image(
        &mut self,
        op: cherenkov_shader::lanes::ImageOp<'_>,
        _: &mut [cherenkov_shader::lanes::Lanes; 4],
        _: &cherenkov_shader::lanes::Mask,
    ) {
        unreachable!(
            "a backdrop effect's entry takes a pixel and its parameters, no texture: {op:?}"
        );
    }
}

/// The content reads a content-effect shader calls (`content_sample(q)`),
/// against one isolated layer window. Reads return premultiplied extended
/// linear Display P3 and transparent outside the silhouette bounds.
#[cfg(feature = "shaders")]
struct ContentHost<'a> {
    window: &'a [[f32; 4]],
    w: usize,
    top: usize,
    bottom: usize,
    bounds: IRect,
    space: BlendSpace,
}

#[cfg(feature = "shaders")]
impl ContentHost<'_> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "clamped finite coordinates map to bounded window indices"
    )]
    fn sample(&self, qx: f32, qy: f32) -> [f32; 4] {
        if !qx.is_finite() || !qy.is_finite() {
            return [0.0; 4];
        }
        let fx = qx - 0.5;
        let fy = qy - 0.5;
        let x0 = fx.floor() as i32;
        let y0 = fy.floor() as i32;
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let texel = |ix: i32, iy: i32| -> [f32; 4] {
            if ix < self.bounds.x0
                || ix >= self.bounds.x1
                || iy < self.bounds.y0
                || iy >= self.bounds.y1
                || ix < 0
                || ix >= self.w as i32
                || iy < self.top as i32
                || iy >= self.bottom as i32
            {
                return [0.0; 4];
            }
            self.window[(iy as usize - self.top) * self.w + ix as usize]
        };
        let c00 = texel(x0, y0);
        let c10 = texel(x0 + 1, y0);
        let c01 = texel(x0, y0 + 1);
        let c11 = texel(x0 + 1, y0 + 1);
        let mut c = from_fn(|k| {
            let top = (c10[k] - c00[k]).mul_add(tx, c00[k]);
            let bot = (c11[k] - c01[k]).mul_add(tx, c01[k]);
            (bot - top).mul_add(ty, top)
        });
        if self.space == BlendSpace::SrgbEncoded {
            from_srgb(from_mut(&mut c));
        }
        c
    }
}

#[cfg(feature = "shaders")]
impl Host for ContentHost<'_> {
    fn call(&mut self, function: usize, args: &[Lanes], out: &mut [Lanes], active: &Mask) {
        use crate::render::shader::CONTENT_SAMPLE;
        for (l, &live) in active.iter().enumerate() {
            if !live {
                continue;
            }
            let values = match function {
                CONTENT_SAMPLE => self.sample(args[0][l], args[1][l]),
                other => unreachable!("the content prelude declares no host function {other}"),
            };
            for (slot, value) in out.iter_mut().zip(values) {
                slot[l] = value;
            }
        }
    }

    fn image(&mut self, op: ImageOp<'_>, _: &mut [Lanes; 4], _: &Mask) {
        unreachable!(
            "a content effect's entry takes a pixel and its parameters, no texture: {op:?}"
        );
    }
}

/// Evaluates `effect`'s content shader over the band rows intersecting
/// `effect.bounds`, reading from the isolated `window` and writing shaded
/// pixels in `dst_space` into `out` (`w * bh`).
#[cfg(feature = "shaders")]
#[expect(
    clippy::cast_precision_loss,
    reason = "device pixel coordinates fit f32"
)]
fn shade_content_effect(
    effect: &ContentEffectRun,
    window: &[[f32; 4]],
    (width, top, bottom): (usize, usize, usize),
    src_space: BlendSpace,
    out: &mut [[f32; 4]],
    (band_y0, bh): (usize, usize),
    dst_space: BlendSpace,
) {
    let y_lo = usize::try_from(effect.bounds.y0)
        .unwrap_or(0)
        .max(band_y0)
        .min(band_y0 + bh);
    let y_hi = usize::try_from(effect.bounds.y1)
        .unwrap_or(0)
        .max(band_y0)
        .min(band_y0 + bh);
    let x_lo = usize::try_from(effect.bounds.x0).unwrap_or(0).min(width);
    let x_hi = usize::try_from(effect.bounds.x1).unwrap_or(0).min(width);
    if y_lo >= y_hi || x_lo >= x_hi {
        return;
    }

    let compiled = &*effect.program;
    let program = &compiled.program;
    let mut regs = program.registers();
    for (&reg, &value) in compiled.params.iter().zip(effect.params.iter()) {
        regs.splat(reg, value);
    }
    let mut host = ContentHost {
        window,
        w: width,
        top,
        bottom,
        bounds: effect.bounds,
        space: src_space,
    };
    let local = effect.local;
    let mut at = [0usize; LANES];
    for qy in (y_lo & !1..y_hi).step_by(2) {
        for x0 in (x_lo & !1..x_hi).step_by(LANES / 2) {
            let mut active = [false; LANES];
            for lane in 0..LANES {
                let px = x0 + (lane >> 2) * 2 + (lane & 1);
                let py = qy + ((lane >> 1) & 1);
                let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                let (sdf, nx, ny) = box_sdf_at(&effect.clip, cx, cy);
                let inside = (x_lo..x_hi).contains(&px) && (y_lo..y_hi).contains(&py);
                active[lane] = inside;
                at[lane] = if inside {
                    (py - band_y0) * width + px
                } else {
                    0
                };
                let values = [
                    cx,
                    cy,
                    sdf,
                    nx,
                    ny,
                    effect.size[0],
                    effect.size[1],
                    effect.scale,
                    local[0].mul_add(cx, local[2].mul_add(cy, local[4])),
                    local[1].mul_add(cx, local[3].mul_add(cy, local[5])),
                ];
                for (&reg, value) in compiled.pixel.iter().zip(values) {
                    regs.get_mut(reg)[lane] = value;
                }
            }
            if !active.contains(&true) {
                continue;
            }
            let done = program.run(&mut regs, active, &mut host);
            let result = program.result();
            for lane in 0..LANES {
                if !done[lane] {
                    continue;
                }
                let mut pixel = from_fn(|k| regs.get(result[k])[lane]);
                if dst_space == BlendSpace::SrgbEncoded {
                    to_srgb(from_mut(&mut pixel));
                }
                out[at[lane]] = pixel;
            }
        }
    }
}

/// The distance, normal and union coverage of pixel `(px, py)`, shared
/// by capture planning and member compositing: the union field when the
/// member is in a union, the SDF effect's own clip distance otherwise.
#[expect(clippy::cast_precision_loss, reason = "pixel coordinates are small")]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn sample_field(
    effect: &SampleEffect,
    union: Option<&UnionSample>,
    px: usize,
    py: usize,
) -> ((f32, f32, f32), f32) {
    let (x, y) = (px as f32 + 0.5, py as f32 + 0.5);
    union.map_or_else(
        || match effect {
            SampleEffect::Sdf(sdf) => (box_sdf_at(&sdf.clip, x, y), 1.0),
            SampleEffect::None | SampleEffect::Color(_) => {
                unreachable!("only union members and SDF effects evaluate a field")
            }
            #[cfg(feature = "shaders")]
            SampleEffect::Shader(_) => {
                unreachable!("a shader member's field is evaluated by `shader_field`")
            }
        },
        |u| {
            let (d, nx, ny, own, width) = union_field_at(u, x, y);
            let coverage = own * (0.5 - (d - u.outer) / width).clamp(0.0, 1.0);
            ((d, nx, ny), coverage)
        },
    )
}

/// The union field at `(x, y)`: `(field, nx, ny, w_own, w)` — every
/// member's distance and gradient folded in ascending order with the
/// quadratic smin, the folded gradient's unit normal, this member's
/// ownership weight `a_ord / Σ_j a_j`, and the folded gradient's length
/// (the field's pixel width). `k == 0` (a lone `outer` member) folds to
/// the member's own field. `a_i = clamp(0.5 + f_i/|∇d₂ − ∇d_i|, 0, 1)`
/// with `f_i = d₂ − d_i` against the member's nearest competitor — a
/// hard step only where `|∇d₂ − ∇d_i| < 1e-6` (coincident shapes), an
/// exact `f_i == 0` tie going to the earliest member in paint order.
/// The same math as `union_field` in the GPU's `union.wgsl`, in f32.
// `const` items keep `clippy::inline_always` from firing here; the
// attribute is still required so the pixel loop compiles under the
// dispatched CPU level.
#[inline(always)]
fn union_field_at(
    union: &crate::render::lower::UnionSample,
    x: f32,
    y: f32,
) -> (f32, f32, f32, f32, f32) {
    const MAX: usize = cherenkov::BackdropUnion::MAX_MEMBERS as usize;
    // The planner enforces the cap. Initialize only the live members:
    // clearing three maximum-size arrays here otherwise costs a memory
    // primitive for every pixel, including footprint-planning samples.
    let mut fields = ArrayVec::<_, MAX>::new();
    for member in union.members.iter() {
        fields.push(box_sdf_at(&member.clip, x, y));
    }
    let count = fields.len();
    let ord = union.ord as usize;
    // Insertion sort of member indexes by distance in `total_cmp`
    // order — like the oracle's `sort_by` and the GPU fold: exact ties
    // keep paint order, and a −0.0/+0.0 pair resolves the same on every
    // engine.
    let mut order = ArrayVec::<usize, MAX>::new();
    for i in 0..count {
        order.push(i);
        let mut j = i;
        while j > 0 && fields[order[j - 1]].0.total_cmp(&fields[i].0) == std::cmp::Ordering::Greater
        {
            order[j] = order[j - 1];
            j -= 1;
        }
        order[j] = i;
    }
    let (mut field, gx, gy) = fields[order[0]];
    let mut grad = (gx, gy);
    for &j in order.iter().skip(1) {
        let (distance, gx, gy) = fields[j];
        let blend = (union.k - (distance - field)).max(0.0) / union.k;
        field = (blend * blend * union.k).mul_add(-0.25, field);
        let share = 0.5 * blend;
        grad.0 = share.mul_add(gx - grad.0, grad.0);
        grad.1 = share.mul_add(gy - grad.1, grad.1);
    }
    let width = grad.0.hypot(grad.1).max(1e-6);
    let (nx, ny) = (grad.0 / width, grad.1 / width);
    // `a_j` per member against its nearest competitor (`order[0]`, or
    // `order[1]` when `j` is the argmin itself).
    let w_own = if count == 1 {
        1.0
    } else {
        let mut sum = 0.0f32;
        let mut own = 0.0f32;
        for j in 0..count {
            let other = if order[0] == j { order[1] } else { order[0] };
            let f = fields[other].0 - fields[j].0;
            let slope = (fields[other].1 - fields[j].1).hypot(fields[other].2 - fields[j].2);
            let a = if slope < 1e-6 {
                if f > 0.0 || (f == 0.0 && j == order[0]) {
                    1.0
                } else {
                    0.0
                }
            } else {
                (0.5 + f / slope).clamp(0.0, 1.0)
            };
            sum += a;
            if j == ord {
                own = a;
            }
        }
        own / sum
    };
    (field, nx, ny, w_own, width)
}

/// The Euclidean length of `(x, y)` — WGSL's `length`.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn length(x: f32, y: f32) -> f32 {
    x.hypot(y)
}

/// The signed distance and unit outward normal of device point `(x, y)`
/// to `clip`'s boundary — the shader's `device_sdf` in f32: the point
/// mapped into box-local space by `inv`, the box's distance and outward
/// normal evaluated there, the normal mapped back by `inv`'s transpose
/// and normalised, and the distance divided by the same stretch.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn box_sdf_at(clip: &BoxClip, x: f32, y: f32) -> (f32, f32, f32) {
    let m = &clip.inv;
    let (px, py) = (
        m[0].mul_add(x, m[2].mul_add(y, m[4])),
        m[1].mul_add(x, m[3].mul_add(y, m[5])),
    );
    let (d, gx, gy) = clip.shape.sdf_sample(px, py);
    let (dx, dy) = (m[0].mul_add(gx, m[1] * gy), m[2].mul_add(gx, m[3] * gy));
    let len = length(dx, dy).max(1e-6);
    (d / len, dx / len, dy / len)
}

/// The plain sample of `capture` at device pixel `(px, py)`, whose kept
/// row starts at `crow`: the texel itself on a 1:1 capture, the bilinear
/// sample at the pixel centre on a reduced one.
#[expect(
    clippy::cast_precision_loss,
    reason = "pixels stay well below f32's integer bound"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn pixel_sample(capture: &Capture, px: usize, py: usize, crow: usize) -> [f32; 4] {
    if capture.scale.is_full() {
        capture.buf[crow + px - capture.x0]
    } else {
        capture_sample(capture, px as f32 + 0.5, py as f32 + 0.5)
    }
}

/// Bilinear sample of `capture` at device point `(x, y)`: `(x, y) · s` on
/// the capture grid, texel centres at integer + 0.5, clamped to the
/// capture region — the GPU's `backdrop_sample` convention.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the coordinates are clamped into the capture first"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn capture_sample(capture: &Capture, x: f32, y: f32) -> [f32; 4] {
    let s = capture.scale.get();
    let fx = (x.mul_add(s, -(capture.x0 as f32)) - 0.5).clamp(0.0, capture.w as f32 - 1.0);
    let fy = (y.mul_add(s, -(capture.y0 as f32)) - 0.5).clamp(0.0, capture.rows as f32 - 1.0);
    let (x_lo, y_lo) = (fx.floor() as usize, fy.floor() as usize);
    let (x_hi, y_hi) = (
        (x_lo + 1).min(capture.w - 1),
        (y_lo + 1).min(capture.rows - 1),
    );
    let (tx, ty) = (fx - x_lo as f32, fy - y_lo as f32);
    let at = |x: usize, y: usize| capture.buf[y * capture.w + x];
    let (c00, c10, c01, c11) = (
        at(x_lo, y_lo),
        at(x_hi, y_lo),
        at(x_lo, y_hi),
        at(x_hi, y_hi),
    );
    let mix = |a: [f32; 4], b: [f32; 4], t: f32| {
        [
            (b[0] - a[0]).mul_add(t, a[0]),
            (b[1] - a[1]).mul_add(t, a[1]),
            (b[2] - a[2]).mul_add(t, a[2]),
            (b[3] - a[3]).mul_add(t, a[3]),
        ]
    };
    mix(mix(c00, c10, tx), mix(c01, c11, tx), ty)
}

/// Bilinear sample of `capture`'s level `k` at device point `(x, y)`:
/// `(x, y) · s / 2^k` on the level's grid, texel centres at integer +
/// 0.5, clamped to the kept rows — the GPU's `backdrop_sample_at`
/// convention.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the coordinates are clamped into the capture first"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn capture_sample_at(capture: &Capture, x: f32, y: f32, k: u32) -> [f32; 4] {
    if k == 0 {
        return capture_sample(capture, x, y);
    }
    let level = &capture.levels[k as usize - 1];
    if level.rows == 0 {
        unreachable!(
            "capture_rows keeps every level's tap rows for each sampled device row, \
             so a sampled level holds at least one row"
        );
    }
    let div = (1u64 << k) as f32;
    let s = capture.scale.get();
    // Level-k texel coordinates relative to the region's origin; `y0`
    // shifts them to the kept rows' window.
    let fx = (x.mul_add(s, -(capture.x0 as f32)) / div - 0.5).clamp(0.0, level.w as f32 - 1.0);
    let fy = (y.mul_add(s, -(capture.ry0 as f32)) / div - 0.5 - level.y0 as f32)
        .clamp(0.0, level.rows as f32 - 1.0);
    let (x_lo, y_lo) = (fx.floor() as usize, fy.floor() as usize);
    let (x_hi, y_hi) = ((x_lo + 1).min(level.w - 1), (y_lo + 1).min(level.rows - 1));
    let (tx, ty) = (fx - x_lo as f32, fy - y_lo as f32);
    let at = |x: usize, y: usize| level.buf[y * level.w + x];
    let (c00, c10, c01, c11) = (
        at(x_lo, y_lo),
        at(x_hi, y_lo),
        at(x_lo, y_hi),
        at(x_hi, y_hi),
    );
    let mix = |a: [f32; 4], b: [f32; 4], t: f32| {
        [
            (b[0] - a[0]).mul_add(t, a[0]),
            (b[1] - a[1]).mul_add(t, a[1]),
            (b[2] - a[2]).mul_add(t, a[2]),
            (b[3] - a[3]).mul_add(t, a[3]),
        ]
    };
    mix(mix(c00, c10, tx), mix(c01, c11, tx), ty)
}

/// Trilinear sample of `capture`'s pyramid at device point `(x, y)`:
/// `level` clamped to `[0, n − 1]`, bilinear at `floor(level)` and
/// `ceil(level)` mixed by `fract(level)` — the GPU's
/// `backdrop_sample_level` convention.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the level is clamped into the pyramid first"
)]
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn capture_sample_level(capture: &Capture, x: f32, y: f32, level: f32) -> [f32; 4] {
    let n = capture.levels.len() as u32 + 1;
    let lc = level.clamp(0.0, (n - 1) as f32);
    let k0 = lc.floor() as u32;
    let k1 = (k0 + 1).min(n - 1);
    let lo = capture_sample_at(capture, x, y, k0);
    let hi = capture_sample_at(capture, x, y, k1);
    let t = lc - k0 as f32;
    [
        (hi[0] - lo[0]).mul_add(t, lo[0]),
        (hi[1] - lo[1]).mul_add(t, lo[1]),
        (hi[2] - lo[2]).mul_add(t, lo[2]),
        (hi[3] - lo[3]).mul_add(t, lo[3]),
    ]
}

/// Convert a premultiplied pixel between linear and sRGB-encoded
/// storage.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn move_space<S: Simd>(
    simd: S,
    px: [f32; 4],
    from: cherenkov::BlendSpace,
    to: cherenkov::BlendSpace,
) -> [f32; 4] {
    if from == to {
        px
    } else if to == cherenkov::BlendSpace::SrgbEncoded {
        convert_packed::<S, true>(simd, px)
    } else {
        convert_packed::<S, false>(simd, px)
    }
}

/// A member draw's linear premultiplied source in the level's storage
/// space: members composite with each other in the level's space.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn member<S: Simd>(simd: S, px: [f32; 4], space: cherenkov::BlendSpace) -> [f32; 4] {
    move_space(simd, px, cherenkov::BlendSpace::Linear, space)
}

/// Composite `src` onto `dst` blending in `space`: each operand converts
/// from its storage space, the blend applies, and the result lands back
/// in the destination's storage space.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn composite<S: Simd>(
    simd: S,
    mode: cherenkov::BlendMode,
    space: cherenkov::BlendSpace,
    dst_space: cherenkov::BlendSpace,
    src_space: cherenkov::BlendSpace,
    dst: [f32; 4],
    src: [f32; 4],
) -> [f32; 4] {
    move_space(
        simd,
        super::blend::blend(
            mode,
            move_space(simd, dst, dst_space, space),
            move_space(simd, src, src_space, space),
        ),
        space,
        dst_space,
    )
}

/// Clip coverage already resolved to one row and run origin.
#[derive(Clone, Copy, Debug)]
pub struct ClipRun<'a> {
    span: ClipSpan<'a>,
}

#[derive(Clone, Copy, Debug)]
enum ClipSpan<'a> {
    Full,
    Rect { first: usize, last: usize },
    Samples(&'a [f32]),
}

impl<'a> ClipRun<'a> {
    /// Resolve the clip at `x0..` on device row `py` once per span.
    #[must_use]
    #[expect(
        clippy::cast_sign_loss,
        reason = "rectangle edges are clamped non-negative"
    )]
    pub fn new(clip: Option<&ClipCoverage<'a>>, w: usize, x0: usize, py: usize) -> Self {
        let span = match clip {
            None => ClipSpan::Full,
            Some(ClipCoverage::Rect(rect)) => {
                if py < rect.y0.max(0) as usize || py >= rect.y1.max(0) as usize {
                    ClipSpan::Rect { first: 0, last: 0 }
                } else {
                    ClipSpan::Rect {
                        first: (rect.x0.max(0) as usize).saturating_sub(x0),
                        last: (rect.x1.max(0) as usize).saturating_sub(x0),
                    }
                }
            }
            Some(ClipCoverage::Samples { cells, top }) => {
                let row = (py - top) * w;
                ClipSpan::Samples(&cells[row + x0..row + w])
            }
        };
        Self { span }
    }

    /// The clip coverage of the run's `i`th pixel.
    fn at(&self, i: usize) -> f32 {
        match self.span {
            ClipSpan::Full => 1.0,
            ClipSpan::Rect { first, last } => f32::from(i >= first && i < last),
            ClipSpan::Samples(cells) => cells[i],
        }
    }
}

/// Matrix columns operate on the packed pixel's RGB channels, preserving
/// `(m0 * r + m1 * g) + m2 * b` without fused operations.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn matrix_pixel<S: Simd>(simd: S, m: &[[f32; 3]; 3], rgb: [f32; 4]) -> f32x4<S> {
    let col0 = f32x4::load_array(simd, [m[0][0], m[1][0], m[2][0], 0.0]);
    let col1 = f32x4::load_array(simd, [m[0][1], m[1][1], m[2][1], 0.0]);
    let col2 = f32x4::load_array(simd, [m[0][2], m[1][2], m[2][2], 0.0]);
    simd.add_f32x4(
        simd.add_f32x4(
            simd.mul_f32x4(col0, simd.splat_f32x4(rgb[0])),
            simd.mul_f32x4(col1, simd.splat_f32x4(rgb[1])),
        ),
        simd.mul_f32x4(col2, simd.splat_f32x4(rgb[2])),
    )
}

/// filtrate-core's `srgb_encode` on four channels: the sRGB curve of each
/// linear magnitude, mirrored through zero, with `powf` evaluated as
/// `exp(γ⁻¹·ln x)` under the dispatched level.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn srgb_encode4<S: Simd>(simd: S, linear: f32x4<S>) -> f32x4<S> {
    let magnitude = simd.abs_f32x4(linear);
    let power = exp4(
        simd,
        simd.mul_f32x4(ln4(simd, magnitude), simd.splat_f32x4(SRGB_INVERSE_GAMMA)),
    );
    let curve = simd.mul_add_f32x4(
        power,
        simd.splat_f32x4(SRGB_SCALE),
        simd.splat_f32x4(-SRGB_OFFSET),
    );
    let line = simd.mul_f32x4(magnitude, simd.splat_f32x4(SRGB_SLOPE));
    simd.copysign_f32x4(
        simd.simd_gt_f32x4(magnitude, simd.splat_f32x4(SRGB_LINEAR_BREAK))
            .select(curve, line),
        linear,
    )
}

/// filtrate-core's `srgb_decode` on four channels, the inverse of
/// [`srgb_encode4`].
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn srgb_decode4<S: Simd>(simd: S, encoded: f32x4<S>) -> f32x4<S> {
    let magnitude = simd.abs_f32x4(encoded);
    let base = simd.div_f32x4(
        simd.add_f32x4(magnitude, simd.splat_f32x4(SRGB_OFFSET)),
        simd.splat_f32x4(SRGB_SCALE),
    );
    let curve = exp4(
        simd,
        simd.mul_f32x4(ln4(simd, base), simd.splat_f32x4(SRGB_GAMMA)),
    );
    let line = simd.div_f32x4(magnitude, simd.splat_f32x4(SRGB_SLOPE));
    simd.copysign_f32x4(
        simd.simd_gt_f32x4(magnitude, simd.splat_f32x4(SRGB_ENCODED_BREAK))
            .select(curve, line),
        encoded,
    )
}

/// Converts one packed pixel with the vector transfer functions. Zero
/// alpha returns before division or transfer evaluation; other alpha bits
/// are retained unchanged.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn convert_packed<S: Simd, const ENCODE: bool>(simd: S, pixel: [f32; 4]) -> [f32; 4] {
    let alpha = pixel[3];
    if alpha == 0.0 {
        return [0.0; 4];
    }
    let straight = simd
        .div_f32x4(
            f32x4::load_array(simd, [pixel[0], pixel[1], pixel[2], 0.0]),
            simd.splat_f32x4(alpha),
        )
        .to_array();
    let linear = if ENCODE {
        srgb_encode4(simd, matrix_pixel(simd, &P3_TO_SRGB, straight))
    } else {
        matrix_pixel(
            simd,
            &SRGB_TO_P3,
            srgb_decode4(simd, f32x4::load_array(simd, straight)).to_array(),
        )
    };
    let out = simd.mul_f32x4(linear, simd.splat_f32x4(alpha)).to_array();
    [out[0], out[1], out[2], alpha]
}

/// `matrix_pixel` on four pixels held one channel per vector, with the
/// same `(m0 * r + m1 * g) + m2 * b` order per output channel.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn matrix_quad<S: Simd>(simd: S, m: &[[f32; 3]; 3], rgb: [f32x4<S>; 3]) -> [f32x4<S>; 3] {
    [
        matrix_row(simd, &m[0], rgb),
        matrix_row(simd, &m[1], rgb),
        matrix_row(simd, &m[2], rgb),
    ]
}

/// One output channel of [`matrix_quad`].
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn matrix_row<S: Simd>(simd: S, row: &[f32; 3], rgb: [f32x4<S>; 3]) -> f32x4<S> {
    simd.add_f32x4(
        simd.add_f32x4(
            simd.mul_f32x4(simd.splat_f32x4(row[0]), rgb[0]),
            simd.mul_f32x4(simd.splat_f32x4(row[1]), rgb[1]),
        ),
        simd.mul_f32x4(simd.splat_f32x4(row[2]), rgb[2]),
    )
}

/// `convert_packed` on four pixels at once, one channel per vector, so
/// every lane of the transfer functions carries a pixel. Each pixel's
/// arithmetic is `convert_packed`'s. Returns the converted channel planes
/// for `f32x4::store_four_interleaved`.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn convert_quad<S: Simd, const ENCODE: bool>(simd: S, group: &[[f32; 4]; 4]) -> [f32x4<S>; 4] {
    let [r, g, b, alpha] = f32x4::load_four_interleaved(simd, group.as_flattened());
    let straight = [
        simd.div_f32x4(r, alpha),
        simd.div_f32x4(g, alpha),
        simd.div_f32x4(b, alpha),
    ];
    let rgb = if ENCODE {
        let [r, g, b] = matrix_quad(simd, &P3_TO_SRGB, straight);
        [
            srgb_encode4(simd, r),
            srgb_encode4(simd, g),
            srgb_encode4(simd, b),
        ]
    } else {
        let [r, g, b] = straight;
        matrix_quad(
            simd,
            &SRGB_TO_P3,
            [
                srgb_decode4(simd, r),
                srgb_decode4(simd, g),
                srgb_decode4(simd, b),
            ],
        )
    };
    let zero = simd.splat_f32x4(0.0);
    let transparent = simd.simd_eq_f32x4(alpha, zero);
    [
        transparent.select(zero, simd.mul_f32x4(rgb[0], alpha)),
        transparent.select(zero, simd.mul_f32x4(rgb[1], alpha)),
        transparent.select(zero, simd.mul_f32x4(rgb[2], alpha)),
        transparent.select(zero, alpha),
    ]
}

#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
#[expect(
    clippy::float_cmp,
    reason = "reuse a converted colour only when every source channel is equal"
)]
fn convert_span_in<S: Simd, const ENCODE: bool>(simd: S, pixels: &mut [[f32; 4]]) {
    let (chunks, tail) = pixels.as_chunks_mut::<4>();
    let mut uniform = None;
    for group in chunks {
        // Reuse a uniform run's conversion across blocks, not just within
        // one block. Varying pixels retain the wide path.
        if group[1] == group[0] && group[2] == group[0] && group[3] == group[0] {
            let source = group[0];
            let converted = match uniform {
                Some((previous, converted)) if previous == source => converted,
                _ => convert_packed::<S, ENCODE>(simd, source),
            };
            uniform = Some((source, converted));
            *group = [converted; 4];
            continue;
        }
        uniform = None;
        let out = convert_quad::<S, ENCODE>(simd, group);
        f32x4::store_four_interleaved(out, group.as_flattened_mut());
    }
    for pixel in tail {
        *pixel = convert_packed::<S, ENCODE>(simd, *pixel);
    }
}

/// `convert_span_in` reading `src` and writing `dst`, so a caller that
/// must keep its source pixels converts without first copying them.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn convert_span_from<S: Simd, const ENCODE: bool>(simd: S, src: &[[f32; 4]], dst: &mut [[f32; 4]]) {
    assert_eq!(src.len(), dst.len(), "conversion run length mismatch");
    let (src_chunks, src_tail) = src.as_chunks::<4>();
    let (dst_chunks, dst_tail) = dst.as_chunks_mut::<4>();
    for (from, to) in src_chunks.iter().zip(dst_chunks) {
        let out = convert_quad::<S, ENCODE>(simd, from);
        f32x4::store_four_interleaved(out, to.as_flattened_mut());
    }
    for (from, to) in src_tail.iter().zip(dst_tail) {
        *to = convert_packed::<S, ENCODE>(simd, *from);
    }
}

/// `move_space` over packed pixels, with the same helper for full groups
/// and the tail. Equal spaces preserve every input bit.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
pub fn convert_span<S: Simd>(
    simd: S,
    pixels: &mut [[f32; 4]],
    from: cherenkov::BlendSpace,
    to: cherenkov::BlendSpace,
) {
    if from == to {
        return;
    }
    if to == cherenkov::BlendSpace::SrgbEncoded {
        convert_span_in::<S, true>(simd, pixels);
    } else {
        convert_span_in::<S, false>(simd, pixels);
    }
}

/// Converts `src`, stored in the other blend space, into `to` in `dst`:
/// `convert_span` out of place, with the same per-pixel arithmetic.
///
/// # Panics
/// When `src` and `dst` are not the same length.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn convert_span_into<S: Simd>(
    simd: S,
    src: &[[f32; 4]],
    dst: &mut [[f32; 4]],
    to: cherenkov::BlendSpace,
) {
    if to == cherenkov::BlendSpace::SrgbEncoded {
        convert_span_from::<S, true>(simd, src, dst);
    } else {
        convert_span_from::<S, false>(simd, src, dst);
    }
}

/// Packed source-over, preserving the coverage/clip multiply order and
/// separate destination multiply and add. A blocked clip does not touch
/// destination bits; NaN clip coverage follows the computed path.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn blend_packed<S: Simd, const SRGB: bool>(
    simd: S,
    dst: &mut [f32; 4],
    src: [f32; 4],
    coverage: f32,
    clip: f32,
) {
    if clip <= 0.0 {
        return;
    }
    let scaled = simd.mul_f32x4(
        simd.mul_f32x4(f32x4::load_array(simd, src), simd.splat_f32x4(coverage)),
        simd.splat_f32x4(clip),
    );
    let scaled = if SRGB {
        f32x4::load_array(simd, convert_packed::<S, true>(simd, scaled.to_array()))
    } else {
        scaled
    };
    let inverse = simd.splat_f32x4(1.0 - scaled.to_array()[3]);
    *dst = simd
        .add_f32x4(
            scaled,
            simd.mul_f32x4(f32x4::load_array(simd, *dst), inverse),
        )
        .to_array();
}

/// The clip's presence is selected once per span; every pixel remains
/// packed throughout the arithmetic.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn composite_span_in<S: Simd, C: Source, const SRGB: bool, const CLIPPED: bool>(
    simd: S,
    dst: &mut [[f32; 4]],
    src: &[[f32; 4]],
    cov: C,
    clip: ClipRun<'_>,
) {
    let mut pos = 0;
    while pos + 4 <= dst.len() {
        for lane in 0..4 {
            let i = pos + lane;
            let cc = if CLIPPED { clip.at(i) } else { 1.0 };
            blend_packed::<S, SRGB>(simd, &mut dst[i], src[i], cov.at(i), cc);
        }
        pos += 4;
    }
    for i in pos..dst.len() {
        let cc = if CLIPPED { clip.at(i) } else { 1.0 };
        blend_packed::<S, SRGB>(simd, &mut dst[i], src[i], cov.at(i), cc);
    }
}

/// Composites a run of evaluated `src` pixels over `dst`.
///
/// One pixel is `src_over(dst, member(src * cov * cc, space))`, `cc` the
/// run's clip coverage, pixels with `cc <= 0.0` untouched: a draw's
/// per-pixel expression, unchanged. `dst`, `src` and `cov` are the same
/// length.
///
/// # Panics
/// When `dst`, `src` and `cov` are not the same length.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
pub fn composite_span<S: Simd, C: Source>(
    simd: S,
    dst: &mut [[f32; 4]],
    src: &[[f32; 4]],
    cov: C,
    clip: ClipRun<'_>,
    space: cherenkov::BlendSpace,
) {
    assert_eq!(dst.len(), src.len(), "composite run length mismatch");
    cov.check_len(dst.len());
    match (
        space == cherenkov::BlendSpace::SrgbEncoded,
        !matches!(clip.span, ClipSpan::Full),
    ) {
        (true, true) => composite_span_in::<S, C, true, true>(simd, dst, src, cov, clip),
        (true, false) => composite_span_in::<S, C, true, false>(simd, dst, src, cov, clip),
        (false, true) => composite_span_in::<S, C, false, true>(simd, dst, src, cov, clip),
        (false, false) => composite_span_in::<S, C, false, false>(simd, dst, src, cov, clip),
    }
}

/// `composite_span` specialized to a solid paint `color` (premultiplied
/// linear): the packed source is constant, so the span never reads
/// evaluated pixels. An opaque `color` (`a == 1`) additionally
/// splits each maximal `cov == 1 && cc == 1` run and stores
/// `member(color)` — converted once — directly, without reading `dst`;
/// partial boundaries run the shared packed kernel, which produces the
/// same `member(color)` value at full coverage anyway.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
pub fn composite_solid<S: Simd, C: Source>(
    simd: S,
    dst: &mut [[f32; 4]],
    cov: C,
    clip: ClipRun<'_>,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
) {
    cov.check_len(dst.len());
    // The space conversion divides out alpha, so the converted colour
    // scaled by coverage is the converted coverage-scaled colour: one
    // conversion serves every pixel of the span, and the loop itself is
    // the same in either space.
    let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
        convert_packed::<S, true>(simd, color)
    } else {
        color
    };
    if matches!(clip.span, ClipSpan::Full) {
        composite_solid_in::<S, C, false>(simd, dst, cov, clip, stored);
    } else {
        composite_solid_in::<S, C, true>(simd, dst, cov, clip, stored);
    }
}

/// Stores four identical solid pixels from precomputed channel planes.
/// This opaque-only store keeps the interleaved SIMD instruction without
/// transposing the ordinary composition or conversion paths.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level"
)]
#[inline(always)]
fn store_solid_block<S: Simd>(planes: [f32x4<S>; 4], pixels: &mut [[f32; 4]; 4]) {
    // SAFETY: `[[f32; 4]; 4]` is layout-identical to `[f32; 16]`.
    f32x4::store_four_interleaved(planes, unsafe {
        &mut *pixels.as_mut_ptr().cast::<[f32; 16]>()
    });
}

/// `composite_solid`'s per-space loop; see it for the contract.
#[expect(clippy::float_cmp, reason = "full coverage is the exact value 1.0")]
#[expect(
    clippy::inline_always,
    clippy::suboptimal_flops,
    reason = "compiled under the dispatched CPU level; avoids libm fmaf on baseline x86_64"
)]
#[inline(always)]
fn composite_solid_in<S: Simd, C: Source, const CLIPPED: bool>(
    simd: S,
    dst: &mut [[f32; 4]],
    cov: C,
    clip: ClipRun<'_>,
    stored: [f32; 4],
) {
    // The conversion keeps alpha, so `stored` is opaque exactly when the
    // paint colour is.
    let opaque = stored[3] == 1.0;
    let stored_planes = [
        simd.splat_f32x4(stored[0]),
        simd.splat_f32x4(stored[1]),
        simd.splat_f32x4(stored[2]),
        simd.splat_f32x4(stored[3]),
    ];
    if !CLIPPED && opaque && cov.full() {
        let (groups, tail) = dst.as_chunks_mut::<4>();
        for group in groups {
            store_solid_block(stored_planes, group);
        }
        for pixel in tail {
            *pixel = stored;
        }
        return;
    }
    if !CLIPPED && cov.full() {
        let stored_vec = f32x4::load_array(simd, stored);
        let inv = simd.splat_f32x4(1.0 - stored[3]);
        let (groups, tail) = dst.as_chunks_mut::<4>();
        for group in groups {
            for pixel in group.iter_mut() {
                *pixel = simd
                    .add_f32x4(
                        stored_vec,
                        simd.mul_f32x4(f32x4::load_array(simd, *pixel), inv),
                    )
                    .to_array();
            }
        }
        for pixel in tail {
            *pixel = simd
                .add_f32x4(
                    stored_vec,
                    simd.mul_f32x4(f32x4::load_array(simd, *pixel), inv),
                )
                .to_array();
        }
        return;
    }
    if !CLIPPED && let Some(u) = cov.uniform() {
        let stored_vec = f32x4::load_array(simd, stored);
        let scaled = simd.mul_f32x4(stored_vec, simd.splat_f32x4(u));
        let inv = simd.splat_f32x4(1.0 - stored[3] * u);
        let (groups, tail) = dst.as_chunks_mut::<4>();
        for group in groups {
            for pixel in group.iter_mut() {
                *pixel = simd
                    .add_f32x4(scaled, simd.mul_f32x4(f32x4::load_array(simd, *pixel), inv))
                    .to_array();
            }
        }
        for pixel in tail {
            *pixel = simd
                .add_f32x4(scaled, simd.mul_f32x4(f32x4::load_array(simd, *pixel), inv))
                .to_array();
        }
        return;
    }
    let count = dst.len();
    let mut pos = 0;
    while pos < count {
        if opaque && cov.at(pos) == 1.0 && (!CLIPPED || clip.at(pos) == 1.0) {
            let start = pos;
            while pos < count && cov.at(pos) == 1.0 && (!CLIPPED || clip.at(pos) == 1.0) {
                pos += 1;
            }
            let (groups, tail) = dst[start..pos].as_chunks_mut::<4>();
            for group in groups {
                store_solid_block(stored_planes, group);
            }
            for pixel in tail {
                *pixel = stored;
            }
        } else if pos + 4 <= count {
            for lane in 0..4 {
                let i = pos + lane;
                let cc = if CLIPPED { clip.at(i) } else { 1.0 };
                blend_packed::<S, false>(simd, &mut dst[i], stored, cov.at(i), cc);
            }
            pos += 4;
        } else {
            let cc = if CLIPPED { clip.at(pos) } else { 1.0 };
            blend_packed::<S, false>(simd, &mut dst[pos], stored, cov.at(pos), cc);
            pos += 1;
        }
    }
}

/// Shades one positive coverage source under the dispatched CPU level without
/// enum dispatch, used by glyph (`&[u8]`) and silhouette (`&[f32]`) masks.
#[expect(
    clippy::too_many_arguments,
    clippy::cast_sign_loss,
    reason = "integer crop inlines into the caller in release; each pixel kernel has its own SIMD boundary"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "integer crop inlines into the caller in release; each pixel kernel has its own SIMD boundary"
    ),
    inline(always)
)]
fn shade_source<S: Simd, C: Source>(
    simd: S,
    dst: &mut [[f32; 4]],
    cov: C,
    range: Range<usize>,
    py: usize,
    w: usize,
    paint: &PaintData,
    clip: Option<&ClipCoverage<'_>>,
    space: cherenkov::BlendSpace,
    src: &mut [MaybeUninit<[f32; 4]>],
) {
    let (range, cov, clip) = if let Some(ClipCoverage::Rect(rect)) = clip {
        if py < rect.y0.max(0) as usize || py >= rect.y1.max(0) as usize {
            return;
        }
        let start = range.start.max(rect.x0.max(0) as usize);
        let end = range.end.min(rect.x1.max(0) as usize);
        if start >= end {
            return;
        }
        let cov = cov.slice(start - range.start..end - range.start);
        (start..end, cov, None)
    } else {
        (range, cov, clip)
    };
    if let PaintData::Solid(color) = paint {
        let clip = ClipRun::new(clip, w, range.start, py);
        let dst = &mut dst[range];
        let color = *color;
        simd.vectorize(
            #[inline(always)]
            move || composite_solid(simd, dst, cov, clip, color, space),
        );
        return;
    }
    simd.vectorize(
        #[inline(always)]
        move || {
            let mut x = range.start;
            while x < range.end {
                let n = (range.end - x).min(SPAN_CHUNK);
                let src = paint.eval_span(simd, x, py, &mut src[..n]);
                let clip = ClipRun::new(clip, w, x, py);
                let dst = &mut dst[x..x + n];
                let slice = cov.slice(x - range.start..x - range.start + n);
                composite_span(simd, dst, src, slice, clip, space);
                x += n;
            }
        },
    );
}

/// Shades one positive compiler run under the dispatched CPU level.
#[expect(
    clippy::too_many_arguments,
    clippy::cast_sign_loss,
    reason = "integer crop inlines into the caller in release; each pixel kernel has its own SIMD boundary"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "integer crop inlines into the caller; each pixel kernel has its own SIMD boundary"
    ),
    inline(always)
)]
fn shade_run<S: Simd>(
    simd: S,
    dst: &mut [[f32; 4]],
    cov: Run<'_>,
    range: Range<usize>,
    py: usize,
    w: usize,
    paint: &PaintData,
    clip: Option<&ClipCoverage<'_>>,
    space: cherenkov::BlendSpace,
    src: &mut [MaybeUninit<[f32; 4]>],
) {
    let (range, cov, clip) = if let Some(ClipCoverage::Rect(rect)) = clip {
        if py < rect.y0.max(0) as usize || py >= rect.y1.max(0) as usize {
            return;
        }
        let start = range.start.max(rect.x0.max(0) as usize);
        let end = range.end.min(rect.x1.max(0) as usize);
        if start >= end {
            return;
        }
        let cov = cov.slice(start - range.start..end - range.start);
        (start..end, cov, None)
    } else {
        (range, cov, clip)
    };
    if let PaintData::Solid(color) = paint {
        let clip = ClipRun::new(clip, w, range.start, py);
        let dst = &mut dst[range];
        let color = *color;
        // Isolate the solid kernel from the paint evaluators' register pressure.
        // Capture the span context by value across the SIMD boundary.
        simd.vectorize(
            #[inline(always)]
            move || match cov {
                Run::Uniform(c) => composite_solid(simd, dst, c, clip, color, space),
                Run::Samples(c) => composite_solid(simd, dst, c, clip, color, space),
                Run::Slice(c) => composite_solid(simd, dst, c, clip, color, space),
            },
        );
        return;
    }
    simd.vectorize(
        #[inline(always)]
        move || {
            let mut x = range.start;
            while x < range.end {
                let n = (range.end - x).min(SPAN_CHUNK);
                let src = paint.eval_span(simd, x, py, &mut src[..n]);
                let clip = ClipRun::new(clip, w, x, py);
                let dst = &mut dst[x..x + n];
                match cov.slice(x - range.start..x - range.start + n) {
                    Run::Uniform(c) => composite_span(simd, dst, src, c, clip, space),
                    Run::Samples(c) => composite_span(simd, dst, src, c, clip, space),
                    Run::Slice(c) => composite_span(simd, dst, src, c, clip, space),
                }
                x += n;
            }
        },
    );
}

/// `(draws, edges)` stats for an item list.
fn stats(items: &[Item]) -> (u32, u32) {
    let (mut draws, mut edges) = (0_u32, 0_u32);

    for item in items {
        if matches!(
            item,
            Item::Rect { .. }
                | Item::Ellipse { .. }
                | Item::RoundedRect { .. }
                | Item::Capsule { .. }
                | Item::ConvexPoly { .. }
                | Item::Polyline { .. }
                | Item::LongPolyline { .. }
                | Item::Silhouette { .. }
                | Item::Project(_)
        ) {
            draws += 1;
        }
        if let Item::Draw { edges: e, .. } = item {
            draws += 1;
            edges += u32::try_from(e.len()).unwrap_or(u32::MAX);
        }
    }
    (draws, edges)
}

/// The rows `union`'s capture covers for the surface band
/// `[y0, y1)`: the union's rows within `reach` of the band.
fn kept_rows(union: &IRect, reach: usize, band: (usize, usize), h: usize) -> (usize, usize) {
    let kept0 = usize::try_from(union.y0)
        .unwrap_or(0)
        .max(band.0.saturating_sub(reach));
    let kept1 = usize::try_from(union.y1)
        .unwrap_or(0)
        .min(band.1.saturating_add(reach).min(h));
    (kept0, kept1)
}

/// A band's working background; the public output remains linear P3.
/// A surface storing sRGB-encoded values keeps that space through the
/// band. A linear surface whose every root composite is normal sRGB
/// keeps that working space too, instead of converting the destination
/// at every group; there, backdrop captures and filter windows retain
/// their linear root canvas.
#[derive(Clone, Copy)]
struct Background {
    color: [f32; 4],
    space: cherenkov::BlendSpace,
}

impl Background {
    /// The background of a surface cleared to premultiplied linear
    /// `clear` and storing `storage`.
    fn new(
        level: fearless_simd::Level,
        items: &[Item],
        (clear, storage): ([f32; 4], cherenkov::BlendSpace),
        has_backdrop: bool,
    ) -> Self {
        use cherenkov::{BlendMode, BlendSpace};
        let encoded = || Self {
            color: cherenkov_simd::dispatch!(level, simd =>
                move_space(simd, clear, BlendSpace::Linear, BlendSpace::SrgbEncoded)),
            space: BlendSpace::SrgbEncoded,
        };
        if storage == BlendSpace::SrgbEncoded {
            return encoded();
        }
        let linear = Self {
            color: clear,
            space: BlendSpace::Linear,
        };
        if has_backdrop || items.is_empty() {
            return linear;
        }
        let mut depth = 0;
        for item in items {
            match item {
                Item::PushIsolate { space } => {
                    if depth == 0 && *space != BlendSpace::SrgbEncoded {
                        return linear;
                    }
                    depth += 1;
                }
                Item::PopIsolate { blend, .. } => {
                    depth -= 1;
                    if depth == 0 && *blend != (BlendMode::Normal, BlendSpace::SrgbEncoded) {
                        return linear;
                    }
                }
                Item::PushFilter { .. } => return linear,
                #[cfg(feature = "shaders")]
                Item::PushContentEffect { .. } => return linear,
                _ if depth == 0 => return linear,
                _ => {}
            }
        }
        encoded()
    }
}

/// Fills a band buffer with a constant colour using wide sequential SIMD
/// stores (`stp q0, q0` on `aarch64` so LLVM never de-vectorizes `[f32; 4]`
/// fills into scalar 64-byte-strided GPR pairs).
fn fill_solid_band(level: fearless_simd::Level, slice: &mut [[f32; 4]], color: [f32; 4]) {
    #[cfg(target_arch = "aarch64")]
    {
        let _ = level;
        let blocks = slice.len() / 4;
        if blocks > 0 {
            let dst_ptr = slice.as_mut_ptr();
            // SAFETY: `slice` holds at least `blocks * 4` `[f32; 4]` pixels (`blocks * 64` bytes).
            // `ldr q0` and `stp q0, q0` are mandatory ARMv8.0-A NEON instructions.
            unsafe {
                std::arch::asm!(
                    "ldr q0, [{col}]",
                    "2:",
                    "stp q0, q0, [{dst}], #32",
                    "stp q0, q0, [{dst}], #32",
                    "subs {n}, {n}, #1",
                    "b.ne 2b",
                    col = in(reg) color.as_ptr(),
                    dst = inout(reg) dst_ptr => _,
                    n = inout(reg) blocks => _,
                    out("v0") _,
                    options(nostack),
                );
            }
        }
        for pixel in &mut slice[blocks * 4..] {
            *pixel = color;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        if color.map(f32::to_bits) == [0; 4] {
            slice.fill([0.0; 4]);
            return;
        }
        cherenkov_simd::dispatch!(level, simd => {
            let planes = [
                simd.splat_f32x4(color[0]),
                simd.splat_f32x4(color[1]),
                simd.splat_f32x4(color[2]),
                simd.splat_f32x4(color[3]),
            ];
            let (groups, tail) = slice.as_chunks_mut::<4>();
            for group in groups {
                store_solid_block(planes, group);
            }
            for pixel in tail {
                *pixel = color;
            }
        });
    }
}

/// Shades one band of `slice` rows (`w * bh` pixels, cleared first),
/// starting at device row `y0`.
///
/// With no `Capture` item the band renders `w * bh` pixels as before.
/// When a capture exists, the rows its window needs extend past the
/// band, so the item list runs over an expanded window up to the last
/// top-level capture, then collapses to the band for the rest.
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level so mul_add is one instruction"
    ),
    inline(always)
)]
fn shade(
    level: fearless_simd::Level,
    items: &[Item],
    index: &FrameIndex,
    background: Background,
    slice: &mut [[f32; 4]],
    w: usize,
    y0: usize,
    h: usize,
    scratch: &mut Scratch,
    peak: Option<&std::sync::atomic::AtomicU64>,
    has_backdrop: bool,
    meter: Option<&FrameMeter>,
    precleared: bool,
) -> Result<(), cherenkov::RenderError> {
    let bh = slice.len() / w;
    for (_, capture) in scratch.captures.drain() {
        scratch.buffers.give_color(capture.buf);
    }
    scratch.buffers.meter.reset();
    if !precleared {
        fill_solid_band(level, slice, background.color);
    }
    let surface = (y0, y0 + bh);
    // A surface that used no backdrop group cannot contain a `Capture`,
    // so the scan is skipped outright.
    let top = if has_backdrop {
        top_captures(level, items, surface, (w, h), meter)
    } else {
        TopCaptures::new()
    };
    let window = top
        .iter()
        .filter_map(|(_, rows)| rows.as_ref())
        .fold(surface, |window, rows| {
            (window.0.min(rows.window.0), window.1.max(rows.window.1))
        });
    let last_capture = top
        .iter()
        .rev()
        .find_map(|(i, rows)| rows.as_ref().map(|_| *i));
    let coverage = &mut scratch.coverage;
    let mut pass = BandScratch {
        stack: &mut scratch.stack,
        buffers: &mut scratch.buffers,
        captures: &mut scratch.captures,
    };
    let result = if let Some(last) = last_capture {
        shade_windowed(
            level,
            items,
            index,
            background,
            slice,
            w,
            surface,
            h,
            (window, last),
            coverage,
            (&mut pass, &top),
            meter,
        )
    } else {
        shade_plain(
            level,
            items,
            index,
            slice,
            background.space,
            w,
            surface,
            h,
            coverage,
            (&mut pass, &top),
            meter,
        )
    };
    for plane in scratch.stack.drain(..) {
        scratch.buffers.give_color(plane.buf);
    }
    if scratch.buffers.meter.captured
        && let Some(peak) = peak
    {
        peak.fetch_max(
            (scratch.buffers.meter.delta_peak() * size_of::<[f32; 4]>()) as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    if result.is_ok() && background.space != cherenkov::BlendSpace::Linear {
        cherenkov_simd::dispatch!(level, simd => convert_span(
            simd, slice, background.space, cherenkov::BlendSpace::Linear));
    }
    result
}

/// Plans the top-level captures (captures inside filter scopes are
/// planned by the scope's own windowed run) for the surface band
/// `surface`, last to first. A later capture reads the rows its window
/// covers, including what this group's members drew there when one of
/// them samples before that capture's item; such a capture's window
/// widens the rows this capture covers past the band.
fn top_captures(
    level: fearless_simd::Level,
    items: &[Item],
    surface: (usize, usize),
    size: (usize, usize),
    meter: Option<&FrameMeter>,
) -> TopCaptures {
    // (capture item, its group, the first item sampling the group)
    let mut plan: Vec<(usize, u64, usize)> = Vec::new();
    let mut scope_end = 0;
    for (i, item) in items.iter().enumerate() {
        match item {
            Item::PushFilter { end, .. } if i >= scope_end => {
                scope_end = usize::try_from(*end).unwrap_or(items.len());
            }
            #[cfg(feature = "shaders")]
            Item::PushContentEffect { end, .. } if i >= scope_end => {
                scope_end = usize::try_from(*end).unwrap_or(items.len());
            }
            Item::Capture(capture) if i >= scope_end => {
                plan.push((i, capture.group, usize::MAX));
            }
            Item::Sample { group, .. } => {
                if let Some((_, _, first)) = plan
                    .iter_mut()
                    .find(|(_, g, first)| g == group && *first == usize::MAX)
                {
                    *first = i;
                }
            }
            _ => {}
        }
    }
    let mut top: TopCaptures = plan.iter().map(|&(i, _, _)| (i, None)).collect();
    for k in (0..plan.len()).rev() {
        let (i, _, first) = plan[k];
        let need = top[k + 1..]
            .iter()
            .filter(|(j, _)| first < *j)
            .filter_map(|(_, rows)| rows.as_ref())
            .fold(surface, |need, rows| {
                (need.0.min(rows.window.0), need.1.max(rows.window.1))
            });
        let Item::Capture(capture) = &items[i] else {
            unreachable!("only capture items are planned");
        };
        top[k].1 = capture_rows(level, capture, items, need, size, meter);
    }
    top
}

/// The band's pass with no capture: `run` over the caller's slice.
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level so mul_add is one instruction"
    ),
    inline(always)
)]
fn shade_plain(
    level: fearless_simd::Level,
    items: &[Item],
    index: &FrameIndex,
    slice: &mut [[f32; 4]],
    space: cherenkov::BlendSpace,
    w: usize,
    surface: (usize, usize),
    h: usize,
    acc: &mut Compiler,
    (scratch, top): (&mut BandScratch<'_>, &[(usize, Option<CaptureRows>)]),
    meter: Option<&FrameMeter>,
) -> Result<(), cherenkov::RenderError> {
    let (y0, _) = surface;
    let b = y0 / BAND_H;
    let mut band = Band {
        fb: slice,
        w,
        y0,
        space,
    };
    run_at(
        level,
        items,
        index,
        index.items(b, items),
        items.len(),
        &mut band,
        acc,
        scratch.stack,
        scratch.buffers,
        &mut FrameCtx {
            level,
            surface,
            h,
            captures: scratch.captures,
            top,
            meter,
        },
        0,
    )
}

/// The band's pass with top-level captures: `run` over the expanded
/// `window` rows up to the `last` capture item, then over the band for
/// the rest.
///
/// The window covers the band plus every capture's window rows
/// ([`CaptureRows::window`]); the capture canvas clamps to its region
/// inside it. On success the central rows copy back into `slice` and
/// each live isolation buffer crops to band size.
#[expect(
    clippy::too_many_arguments,
    reason = "the band's captured state travels together"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level so mul_add is one instruction"
    ),
    inline(always)
)]
fn shade_windowed(
    level: fearless_simd::Level,
    items: &[Item],
    index: &FrameIndex,
    background: Background,
    slice: &mut [[f32; 4]],
    w: usize,
    surface: (usize, usize),
    h: usize,
    ((win0, win1), last): ((usize, usize), usize),
    acc: &mut Compiler,
    (scratch, top): (&mut BandScratch<'_>, &[(usize, Option<CaptureRows>)]),
    meter: Option<&FrameMeter>,
) -> Result<(), cherenkov::RenderError> {
    let (y0, y1) = surface;
    let bh = y1 - y0;
    let win1 = win1.min(h);
    let rows = win1 - win0;
    let mut window = scratch.buffers.take_color_dirty(w * rows);
    fill_solid_band(level, &mut window, background.color);
    let mut band = Band {
        fb: &mut window,
        w,
        y0: win0,
        space: background.space,
    };
    // The window's item selection lives in the depth-0 slot; the run
    // and its nested scopes take slots 1 and deeper.
    let mut sel = scratch.buffers.take_sel_items(0, meter);
    index.query_items(0..last + 1, (win0, win1), &mut sel);
    scratch.buffers.charge_sel_items(0, &sel, meter);
    let first_pass = run_at(
        level,
        items,
        index,
        index.selected(&sel, items),
        last + 1,
        &mut band,
        acc,
        scratch.stack,
        scratch.buffers,
        &mut FrameCtx {
            level,
            surface,
            h,
            captures: scratch.captures,
            top,
            meter,
        },
        1,
    );
    scratch.buffers.give_sel_items(0, sel);
    if first_pass.is_ok() {
        // Collapse to the band: the central rows go to the output slice
        // and each live isolation buffer shrinks to band size.
        let first = (y0 - win0) * w;
        slice.copy_from_slice(&window[first..first + w * bh]);
        for plane in scratch.stack.iter_mut() {
            let mut cropped = scratch.buffers.take_color_dirty(w * bh);
            cropped.copy_from_slice(&plane.buf[first..first + w * bh]);
            scratch
                .buffers
                .give_color(std::mem::replace(&mut plane.buf, cropped));
        }
    }
    scratch.buffers.give_color(window);
    first_pass?;
    let mut band = Band {
        fb: slice,
        w,
        y0,
        space: background.space,
    };
    // The aligned band's bins, restricted to the items after the last
    // top-level capture.
    run_at(
        level,
        items,
        index,
        index.items_after(y0 / BAND_H, items, last + 1),
        items.len(),
        &mut band,
        acc,
        scratch.stack,
        scratch.buffers,
        &mut FrameCtx {
            level,
            surface,
            h,
            captures: scratch.captures,
            top,
            meter,
        },
        0,
    )
}

/// A pass's exclusive output, split only by unique atomic band claims.
///
/// The input borrow lasts through the joined raster tasks. Claims never
/// create a shared reference to pixel contents or reuse a claimed band.
struct BandQueue<'a, T> {
    selected: Option<&'a cherenkov::damage::Region>,
    count: usize,
    output: *mut T,
    len: usize,
    chunk_len: NonZeroUsize,
    next: AtomicUsize,
    borrow: PhantomData<&'a mut [T]>,
}

// SAFETY: the queue owns the exclusive input borrow. Its only pixel access
// hands each uniquely claimed, disjoint band to one task; sharing the queue
// never shares pixel references. Moving those elements between tasks needs
// T: Send, not T: Sync. The borrow outlives all claims and joined tasks.
unsafe impl<T: Send> Sync for BandQueue<'_, T> {}

impl<'a, T> BandQueue<'a, T> {
    fn new(
        output: &'a mut [T],
        chunk_len: NonZeroUsize,
        selected: Option<&'a cherenkov::damage::Region>,
    ) -> Self {
        let count = selected.map_or_else(
            || output.len().div_ceil(chunk_len.get()),
            |selected| usize::try_from(selected.pixel_area()).expect("band count fits usize"),
        );
        Self {
            selected,
            count,
            output: output.as_mut_ptr(),
            len: output.len(),
            chunk_len,
            next: AtomicUsize::new(0),
            borrow: PhantomData,
        }
    }

    fn claim_batch(&self, batch: usize) -> Option<Range<usize>> {
        let step = batch.max(1);
        let mut end = 0usize;
        let start = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                if next < self.count {
                    end = next.saturating_add(step).min(self.count);
                    Some(end)
                } else {
                    None
                }
            })
            .ok()?;
        Some(start..end)
    }

    #[expect(
        clippy::mut_from_ref,
        reason = "unique atomic claims partition the exclusively borrowed output"
    )]
    fn band_at(&self, ordinal: usize) -> (usize, &mut [T]) {
        let index = self.selected.map_or(ordinal, |selected| {
            let mut remaining = ordinal;
            for rect in selected.rectangles() {
                let length = rect.height() as usize;
                if remaining < length {
                    return rect.y0() as usize + remaining;
                }
                remaining -= length;
            }
            unreachable!("claimed band lies inside selected coverage")
        });
        let start = index * self.chunk_len.get();
        let len = self.chunk_len.get().min(self.len - start);
        // SAFETY: claim_batch hands each ordinal to at most one caller. The
        // selected region contains disjoint bands within this output, so
        // mapping an ordinal to its band preserves uniqueness and keeps
        // start < len. The exclusive input borrow and this queue borrow keep
        // the allocation alive for the result.
        let band = unsafe { std::slice::from_raw_parts_mut(self.output.add(start), len) };
        (index, band)
    }

    #[cfg(test)]
    fn claim(&self) -> Option<(usize, &mut [T])> {
        self.claim_batch(1).map(|range| self.band_at(range.start))
    }
}

#[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
#[derive(Clone, Copy)]
struct ActiveJob {
    data: *const (),
    run: unsafe fn(*const ()),
}

// SAFETY: `ActiveJob` is only invoked while `BandDispatch` holds an active
// permit (`CLOSED == 0` and `ACTIVE > 0`), during which the caller's stack
// frame stays alive and holds only `Sync` references; the caller never leaves
// `for_each_band` until `CLOSED == 1` and `ACTIVE == 0`.
#[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
unsafe impl Send for ActiveJob {}
// SAFETY: same invariant as `Send` above — read-only invocation through `&` while active.
#[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
unsafe impl Sync for ActiveJob {}

/// Reusable non-blocking band-pass dispatcher sharing the renderer's rayon pool.
///
/// Unlike `rayon::ThreadPool::in_place_scope`, which blocks the caller until
/// every spawned closure wakes from OS sleep even after all bands are finished,
/// `BandDispatch` closes the pass as soon as the band queue drains and waits
/// only for workers that have already entered the active critical section.
pub(super) struct BandDispatch {
    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    state: std::sync::atomic::AtomicUsize,
    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    queued: std::sync::atomic::AtomicUsize,
    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    job: std::cell::UnsafeCell<Option<ActiveJob>>,
    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    done_lock: std::sync::Mutex<()>,
    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    done_cv: std::sync::Condvar,
}

// SAFETY: `job` is mutated only by the single render-thread caller while
// `state == 1` (`CLOSED == 1, ACTIVE == 0`) and read only by workers holding
// an active permit (`ACTIVE > 0` before `CLOSED` is observed).
unsafe impl Sync for BandDispatch {}

impl BandDispatch {
    pub(super) const fn new() -> Self {
        Self {
            #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
            state: std::sync::atomic::AtomicUsize::new(1),
            #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
            queued: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
            job: std::cell::UnsafeCell::new(None),
            #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
            done_lock: std::sync::Mutex::new(()),
            #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
            done_cv: std::sync::Condvar::new(),
        }
    }

    #[cfg(not(any(target_vendor = "apple", target_arch = "wasm32")))]
    #[expect(
        clippy::too_many_lines,
        reason = "scoped panic-safe dispatch guards and lock-free worker entry stay colocated"
    )]
    fn run_pass<F: Fn(&mut Scratch) + Sync>(
        self: &std::sync::Arc<Self>,
        pool: &rayon::ThreadPool,
        scratches: &mut [Scratch],
        run_worker: &F,
    ) {
        struct ScratchSlots<'a> {
            base: *mut Scratch,
            free_mask: std::sync::atomic::AtomicU64,
            _marker: std::marker::PhantomData<&'a mut [Scratch]>,
        }
        // SAFETY: each slot bit grants exclusive `&mut Scratch` access to one worker at a time.
        unsafe impl Sync for ScratchSlots<'_> {}
        impl ScratchSlots<'_> {
            fn acquire(&self) -> Option<usize> {
                let mut m = self.free_mask.load(Ordering::Acquire);
                while m != 0 {
                    let idx = m.trailing_zeros() as usize;
                    match self.free_mask.compare_exchange_weak(
                        m,
                        m & !(1u64 << idx),
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return Some(idx),
                        Err(cur) => m = cur,
                    }
                }
                None
            }

            fn release(&self, idx: usize) {
                self.free_mask.fetch_or(1u64 << idx, Ordering::Release);
            }
        }

        struct WorkerCtx<'a, F> {
            slots: ScratchSlots<'a>,
            run_worker: &'a F,
        }

        struct SlotGuard<'a> {
            slots: &'a ScratchSlots<'a>,
            idx: usize,
        }
        impl Drop for SlotGuard<'_> {
            fn drop(&mut self) {
                self.slots.release(self.idx);
            }
        }

        struct ActiveGuard<'a>(&'a BandDispatch);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                let prev = self.0.state.fetch_sub(2, Ordering::AcqRel);
                if (prev & 1) != 0 && (prev >> 1) == 1 {
                    let _guard = self
                        .0
                        .done_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.0.done_cv.notify_one();
                }
            }
        }

        struct PassGuard<'a>(&'a BandDispatch);
        impl Drop for PassGuard<'_> {
            fn drop(&mut self) {
                let prev = self.0.state.fetch_or(1, Ordering::AcqRel);
                if (prev >> 1) != 0 {
                    for _ in 0..256 {
                        if (self.0.state.load(Ordering::Acquire) >> 1) == 0 {
                            break;
                        }
                        std::hint::spin_loop();
                    }
                    if (self.0.state.load(Ordering::Acquire) >> 1) != 0 {
                        let mut guard = self
                            .0
                            .done_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while (self.0.state.load(Ordering::Acquire) >> 1) != 0 {
                            guard = self
                                .0
                                .done_cv
                                .wait(guard)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        drop(guard);
                    }
                }
                // SAFETY: `CLOSED == 1` and `ACTIVE == 0` with `Acquire` ordering,
                // so no worker can access `self.0.job`.
                unsafe {
                    *self.0.job.get() = None;
                }
            }
        }

        unsafe fn invoke<F: Fn(&mut Scratch) + Sync>(ptr: *const ()) {
            // SAFETY: `ptr` points to `WorkerCtx<F>` kept alive by `PassGuard` while `ACTIVE > 0`.
            let ctx = unsafe { &*ptr.cast::<WorkerCtx<'_, F>>() };
            let Some(idx) = ctx.slots.acquire() else {
                return;
            };
            let _slot_guard = SlotGuard {
                slots: &ctx.slots,
                idx,
            };
            // SAFETY: `idx` was uniquely acquired from `free_mask` and is released on drop.
            let scratch = unsafe { &mut *ctx.slots.base.add(idx) };
            (ctx.run_worker)(scratch);
        }

        let Some((first, rest)) = scratches.split_first_mut() else {
            return;
        };
        let n_helpers = rest.len();
        if n_helpers == 0 {
            run_worker(first);
            return;
        }
        let init_mask = if n_helpers == 64 {
            u64::MAX
        } else {
            (1u64 << n_helpers) - 1
        };
        let ctx = WorkerCtx {
            slots: ScratchSlots {
                base: rest.as_mut_ptr(),
                free_mask: std::sync::atomic::AtomicU64::new(init_mask),
                _marker: std::marker::PhantomData,
            },
            run_worker,
        };
        // SAFETY: `state` is `1` (`CLOSED, ACTIVE == 0`) on entry.
        unsafe {
            *self.job.get() = Some(ActiveJob {
                data: std::ptr::from_ref(&ctx).cast::<()>(),
                run: invoke::<F>,
            });
        }
        let _pass_guard = PassGuard(self);
        // Publish OPEN (`0`) with `SeqCst` before reading `queued` so Dekker
        // ordering guarantees no queued closure misses OPEN while still counted.
        self.state.store(0, Ordering::SeqCst);
        let already_queued = self.queued.load(Ordering::SeqCst);
        let to_spawn = n_helpers.saturating_sub(already_queued);
        for _ in 0..to_spawn {
            let dispatch = std::sync::Arc::clone(self);
            dispatch.queued.fetch_add(1, Ordering::Relaxed);
            pool.spawn(move || {
                // Decrement `queued` before checking `state` (paired `SeqCst` with caller).
                dispatch.queued.fetch_sub(1, Ordering::SeqCst);
                let mut s = dispatch.state.load(Ordering::SeqCst);
                loop {
                    if (s & 1) != 0 {
                        return;
                    }
                    match dispatch.state.compare_exchange_weak(
                        s,
                        s + 2,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(cur) => s = cur,
                    }
                }
                let _active_guard = ActiveGuard(&dispatch);
                // SAFETY: `ACTIVE > 0` while `CLOSED` was 0 when acquired; caller
                // keeps `job` immutable until `ACTIVE` returns to 0.
                let job = unsafe { *dispatch.job.get() };
                if let Some(job) = job {
                    // SAFETY: `job.data` is valid while `_active_guard` is held.
                    unsafe { (job.run)(job.data) };
                }
            });
        }
        run_worker(first);
    }
    #[cfg_attr(
        any(target_vendor = "apple", target_arch = "wasm32"),
        expect(
            clippy::unused_self,
            reason = "apple and wasm32 dispatch directly on the rayon pool"
        )
    )]
    fn run_workers<F: Fn(&mut Scratch) + Sync>(
        self: &std::sync::Arc<Self>,
        pool: &rayon::ThreadPool,
        scratches: &mut [Scratch],
        run_worker: &F,
    ) {
        #[cfg(target_vendor = "apple")]
        {
            pool.install(|| scratches.par_iter_mut().for_each(run_worker));
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            #[cfg(not(target_arch = "wasm32"))]
            if scratches.len() <= 65 {
                self.run_pass(pool, scratches, run_worker);
                return;
            }
            pool.in_place_scope(|scope| {
                if let Some((first, rest)) = scratches.split_first_mut() {
                    for scratch in rest {
                        scope.spawn(|_| run_worker(scratch));
                    }
                    run_worker(first);
                }
            });
        }
    }
}

/// Runs at most min(bands, workers) tasks, each reusing one retained
/// [`Scratch`] from `scratches`. A claim transfers one or more bands without
/// copying output or allocating. The calling thread runs alongside `tasks - 1`
/// pool workers so it never parks on a handoff condvar.
#[expect(
    clippy::too_many_arguments,
    reason = "band dispatch context travels together"
)]
fn for_each_band<T: Send>(
    pool: &rayon::ThreadPool,
    dispatch: &std::sync::Arc<BandDispatch>,
    scratches: &mut Vec<Scratch>,
    output: &mut [T],
    w: usize,
    h: usize,
    edges: Option<usize>,
    frame_work: Option<usize>,
    active_bytes: Option<usize>,
    meter: &FrameMeter,
    selected: Option<&cherenkov::damage::Region>,
    shade_band: impl Fn(usize, &mut [T], &mut Scratch) -> Result<(), cherenkov::RenderError> + Sync,
) -> Result<(), cherenkov::RenderError> {
    // Size active workers to shading work and output framebuffer size: light
    // frames avoid oversubscribing sleeping threads while large frames fan out
    // with single-band work-stealing so faster cores balance uneven bands.
    #[cfg(target_vendor = "apple")]
    const WORK_PER_WORKER: usize = 65;
    #[cfg(not(target_vendor = "apple"))]
    const WORK_PER_WORKER: usize = 450;
    // Size bandwidth-bound frames (e.g. glyph-only text pages) to enough
    // workers to saturate memory bandwidth without oversubscribing tiny
    // surfaces or hurting per-thread scheduling on mobile SoCs.
    #[cfg(target_vendor = "apple")]
    const BYTES_PER_WORKER: usize = 3 * 1024 * 1024;
    #[cfg(not(target_vendor = "apple"))]
    const BYTES_PER_WORKER: usize = 4 * 1024 * 1024;
    if output.is_empty() || h == 0 {
        return Ok(());
    }
    let output_bytes = active_bytes.unwrap_or_else(|| std::mem::size_of_val(output));
    let chunk_len =
        NonZeroUsize::new(w * h.min(BAND_H)).expect("non-empty raster output has non-zero width");
    let max_band_pixels = chunk_len.get();
    let queue = BandQueue::new(output, chunk_len, selected);
    let max_workers = queue.count.min(pool.current_num_threads()).max(1);
    let bw_tasks = output_bytes / BYTES_PER_WORKER;
    let tasks = frame_work.map_or(max_workers, |work| {
        work.div_ceil(WORK_PER_WORKER)
            .max(bw_tasks)
            .clamp(1, max_workers)
    });
    let batch = 1;
    while scratches.len() < tasks {
        scratches.push(Scratch::new());
    }
    let failed = std::sync::atomic::AtomicBool::new(false);
    let first_err: std::sync::Mutex<Option<cherenkov::RenderError>> = std::sync::Mutex::new(None);
    let run_worker = |scratch: &mut Scratch| {
        let Some(mut range) = queue.claim_batch(batch) else {
            return;
        };
        scratch.prepare(w, edges);
        'outer: loop {
            for ordinal in range {
                if failed.load(std::sync::atomic::Ordering::Relaxed) {
                    break 'outer;
                }
                let (index, band) = queue.band_at(ordinal);
                if let Err(err) = shade_band(index * BAND_H, band, scratch) {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    let mut slot = first_err
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(err);
                    }
                    drop(slot);
                    break 'outer;
                }
            }
            match queue.claim_batch(batch) {
                Some(next) => range = next,
                None => break,
            }
        }
        scratch.finish_pass(Some(meter), max_band_pixels);
    };
    if tasks <= 1 {
        if pool.current_num_threads() <= 1 {
            pool.install(|| run_worker(&mut scratches[0]));
        } else {
            run_worker(&mut scratches[0]);
        }
    } else {
        dispatch.run_workers(pool, &mut scratches[..tasks], &run_worker);
    }
    if let Some(err) = first_err
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(err);
    }
    Ok(())
}

/// Rasterizes the whole surface's items into `fb`, dynamically claiming
/// whole bands. Each task reuses its coverage, isolation and filter-window
/// buffers until no bands remain. All tasks join before the pass returns.
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
pub fn render_bands(
    pool: &rayon::ThreadPool,
    dispatch: &std::sync::Arc<BandDispatch>,
    scratches: &mut Vec<Scratch>,
    level: fearless_simd::Level,
    items: &[Item],
    index: &mut FrameIndex,
    clear: ([f32; 4], cherenkov::BlendSpace),
    fb: &mut [[f32; 4]],
    w: usize,
    h: usize,
    peak: Option<&std::sync::atomic::AtomicU64>,
    has_backdrop: bool,
    meter: &mut FrameMeter,
    selected: Option<&cherenkov::damage::Region>,
) -> Result<(u32, u32), cherenkov::RenderError> {
    index.rebuild(items, w, h);
    meter.record_index(index.heap_bytes());
    let meter = &*meter;
    let index = &*index;
    let stats = stats(items);
    let background = Background::new(level, items, clear, has_backdrop);
    let empty_color = if background.space == cherenkov::BlendSpace::Linear {
        background.color
    } else {
        let mut px = [background.color];
        cherenkov_simd::dispatch!(level, simd => convert_span(
            simd, &mut px, background.space, cherenkov::BlendSpace::Linear));
        px[0]
    };
    for_each_band(
        pool,
        dispatch,
        scratches,
        fb,
        w,
        h,
        index.coverage_capacity(has_backdrop),
        index.frame_work(),
        None,
        meter,
        selected,
        |y0, band, scratch| {
            if !has_backdrop && index.band_is_empty(y0 / BAND_H, items) {
                fill_solid_band(level, band, empty_color);
                return Ok(());
            }
            shade(
                level,
                items,
                index,
                background,
                band,
                w,
                y0,
                h,
                scratch,
                peak,
                has_backdrop,
                Some(meter),
                false,
            )
        },
    )?;
    Ok(stats)
}

/// Blends one resolved glyph mask with precomputed solid-colour parameters
/// directly onto linear `f16` `out_slice`, clipped to `[cx0..cx1, cy0..cy1)`
/// (where `cy0..cy1` are band-relative rows `0..bh`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::inline_always,
    reason = "glyph coordinates fit i32/usize; inlined inside dispatched SIMD loop"
)]
#[inline(always)]
fn blend_glyph_mask_f16<S: Simd>(
    simd: S,
    mask: &crate::render::glyph::GlyphMask,
    ox: i32,
    oy: i32,
    out_slice: &mut [[half::f16; 4]],
    w: usize,
    y0: usize,
    (cx0, cx1, cy0, cy1): (usize, usize, usize, usize),
    stored_f16: [half::f16; 4],
    stored_unit_arr: &[f32; 4],
    stored_unit: f32x4<S>,
    sa_unit: f32,
    opaque: bool,
) {
    let mx0 = ox + mask.left;
    let my0 = oy + mask.top;
    let x_lo = usize::try_from(mx0.max(0)).unwrap_or(0).max(cx0);
    let x_hi = usize::try_from((i64::from(mx0) + i64::from(mask.w)).max(0))
        .unwrap_or(0)
        .min(cx1);
    if x_lo >= x_hi {
        return;
    }
    let y_end = y0 + cy1;
    let y_start = y0 + cy0;
    let y_lo = usize::try_from(my0.max(0))
        .unwrap_or(0)
        .max(y_start)
        .min(y_end)
        - y0;
    let y_hi = usize::try_from((i64::from(my0) + i64::from(mask.h)).max(0))
        .unwrap_or(0)
        .max(y_start)
        .min(y_end)
        - y0;
    if y_lo >= y_hi {
        return;
    }
    let mw = mask.w as usize;
    let m_lo = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
    let span_len = x_hi - x_lo;
    let cov_all = &mask.cov;
    for y in y_lo..y_hi {
        let py = y0 + y;
        let m_row = usize::try_from(py as i32 - my0).unwrap_or(0) * mw + m_lo;
        let cov = &cov_all[m_row..m_row + span_len];
        let dst_row = &mut out_slice[y * w + x_lo..y * w + x_hi];
        let (cov_chunks, cov_rem) = cov.as_chunks::<4>();
        let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<4>();
        for (&cc, dd) in cov_chunks.iter().zip(dst_chunks.iter_mut()) {
            let pack = u32::from_ne_bytes(cc);
            if pack == 0 {
                continue;
            }
            if opaque && pack == u32::MAX {
                *dd = [stored_f16; 4];
                continue;
            }
            #[cfg(target_arch = "aarch64")]
            {
                let ones = 1.0_f32;
                // SAFETY: `dd` is 32 bytes (4 × [f16; 4]) and `stored_unit_arr` is
                // 16 bytes (4 × f32); all instructions are mandatory ARMv8.0-A NEON.
                unsafe {
                    std::arch::asm!(
                        "fmov s6, {pack:w}",
                        "uxtl v6.8h, v6.8b",
                        "uxtl v6.4s, v6.4h",
                        "ucvtf v6.4s, v6.4s",
                        "dup v7.4s, {ones:v}.s[0]",
                        "dup v2.4s, {sau:v}.s[0]",
                        "fmls v7.4s, v6.4s, v2.4s",
                        "ldp q0, q1, [{dst}]",
                        "ldr q2, [{su}]",
                        "fcvtl  v3.4s, v0.4h",
                        "fcvtl2 v4.4s, v0.8h",
                        "fcvtl  v5.4s, v1.4h",
                        "fcvtl2 v0.4s, v1.8h",
                        "fmul v3.4s, v3.4s, v7.s[0]",
                        "fmul v4.4s, v4.4s, v7.s[1]",
                        "fmul v5.4s, v5.4s, v7.s[2]",
                        "fmul v0.4s, v0.4s, v7.s[3]",
                        "fmla v3.4s, v2.4s, v6.s[0]",
                        "fmla v4.4s, v2.4s, v6.s[1]",
                        "fmla v5.4s, v2.4s, v6.s[2]",
                        "fmla v0.4s, v2.4s, v6.s[3]",
                        "fcvtn  v1.4h, v3.4s",
                        "fcvtn2 v1.8h, v4.4s",
                        "fcvtn  v3.4h, v5.4s",
                        "fcvtn2 v3.8h, v0.4s",
                        "stp q1, q3, [{dst}]",
                        dst = in(reg) dd.as_mut_ptr(),
                        su = in(reg) stored_unit_arr.as_ptr(),
                        pack = in(reg) pack,
                        ones = in(vreg) ones,
                        sau = in(vreg) sa_unit,
                        out("v0") _,
                        out("v1") _,
                        out("v2") _,
                        out("v3") _,
                        out("v4") _,
                        out("v5") _,
                        out("v6") _,
                        out("v7") _,
                        options(nostack),
                    );
                }
            }
            #[cfg(not(target_arch = "aarch64"))]
            for j in 0..4 {
                let c = cc[j];
                if c != 0 {
                    if opaque && c == 255 {
                        dd[j] = stored_f16;
                    } else {
                        dd[j].blend_one(
                            simd,
                            stored_f16,
                            stored_unit_arr,
                            stored_unit,
                            sa_unit,
                            false,
                            f32::from(c),
                        );
                    }
                }
            }
        }
        for (&c, d) in cov_rem.iter().zip(dst_rem.iter_mut()) {
            if c != 0 {
                if opaque && c == 255 {
                    *d = stored_f16;
                } else {
                    d.blend_one(
                        simd,
                        stored_f16,
                        stored_unit_arr,
                        stored_unit,
                        sa_unit,
                        false,
                        f32::from(c),
                    );
                }
            }
        }
    }
}

/// Writes one disjoint glyph mask over a constant linear `f16` band background
/// using a precomputed 256-entry `f16` LUT without reading the framebuffer.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_arguments,
    reason = "glyph coordinates fit i32/usize on bounded surfaces"
)]
#[inline]
fn blend_glyph_mask_f16_lut(
    mask: &crate::render::glyph::GlyphMask,
    ox: i32,
    oy: i32,
    out_slice: &mut [[half::f16; 4]],
    w: usize,
    y0: usize,
    (cx0, cx1, cy0, cy1): (usize, usize, usize, usize),
    lut: &[[half::f16; 4]; 256],
) {
    let mx0 = ox + mask.left;
    let my0 = oy + mask.top;
    let x_lo = usize::try_from(mx0.max(0)).unwrap_or(0).max(cx0);
    let x_hi = usize::try_from((i64::from(mx0) + i64::from(mask.w)).max(0))
        .unwrap_or(0)
        .min(cx1);
    if x_lo >= x_hi {
        return;
    }
    let y_end = y0 + cy1;
    let y_start = y0 + cy0;
    let y_lo = usize::try_from(my0.max(0))
        .unwrap_or(0)
        .max(y_start)
        .min(y_end)
        - y0;
    let y_hi = usize::try_from((i64::from(my0) + i64::from(mask.h)).max(0))
        .unwrap_or(0)
        .max(y_start)
        .min(y_end)
        - y0;
    if y_lo >= y_hi {
        return;
    }
    let mw = mask.w as usize;
    let m_lo = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
    let span_len = x_hi - x_lo;
    let cov_all = &mask.cov;
    for y in y_lo..y_hi {
        let py = y0 + y;
        let m_row = usize::try_from(py as i32 - my0).unwrap_or(0) * mw + m_lo;
        let cov = &cov_all[m_row..m_row + span_len];
        let dst_row = &mut out_slice[y * w + x_lo..y * w + x_hi];
        let (cov_chunks, cov_rem) = cov.as_chunks::<4>();
        let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<4>();
        for (&cc, dd) in cov_chunks.iter().zip(dst_chunks.iter_mut()) {
            if u32::from_ne_bytes(cc) == 0 {
                continue;
            }
            *dd = [
                lut[usize::from(cc[0])],
                lut[usize::from(cc[1])],
                lut[usize::from(cc[2])],
                lut[usize::from(cc[3])],
            ];
        }
        for (&c, d) in cov_rem.iter().zip(dst_rem.iter_mut()) {
            if c != 0 {
                *d = lut[usize::from(c)];
            }
        }
    }
}

/// Clears `[cl0..cl1)` of every row in `out_slice` to `empty_f16`, falling
/// back to a single contiguous full-band clear when the span covers nearly the
/// entire width. When `will_shade` is true and the span is narrow (fits in L1D),
/// uses cached stores (`fill_f16_span`) so immediately following glyph/shape
/// writes hit L1D instead of taking DRAM misses after non-temporal eviction.
#[inline]
fn clear_band_x(
    out_slice: &mut [[half::f16; 4]],
    w: usize,
    empty_f16: [half::f16; 4],
    cl0: usize,
    cl1: usize,
    clear_rows: u16,
    will_shade: bool,
) {
    if cl0 >= cl1 || clear_rows == 0 {
        return;
    }
    let a0 = (cl0 & !7).min(w);
    let a1 = cl1.next_multiple_of(8).min(w);
    if a0 >= a1 {
        return;
    }
    let bh = out_slice.len() / w;
    let all_rows = (u32::from(clear_rows) & ((1u32 << bh) - 1)) == ((1u32 << bh) - 1);
    if all_rows && a1 - a0 > (w * 7) / 8 {
        fill_f16_band(out_slice, empty_f16);
    } else if will_shade {
        let mut mask = u32::from(clear_rows) & ((1u32 << bh) - 1);
        while mask != 0 {
            let row_i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let base = row_i * w;
            fill_f16_span(&mut out_slice[base + a0..base + a1], empty_f16);
        }
    } else {
        let mut mask = u32::from(clear_rows) & ((1u32 << bh) - 1);
        while mask != 0 {
            let row_i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let base = row_i * w;
            fill_f16_band(&mut out_slice[base + a0..base + a1], empty_f16);
        }
    }
}

/// Streams an L1-resident `[half::f16; 4]` row into framebuffer memory using
/// non-temporal 64-byte `stnp` stores on non-Apple `aarch64`, eliminating DRAM
/// read-for-ownership traffic on full-frame glyph bands.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn copy_f16_nt(dst: &mut [[half::f16; 4]], src: &[[half::f16; 4]]) {
    assert_eq!(dst.len(), src.len(), "copy_f16_nt length mismatch");
    let mut dst_ptr = dst.as_mut_ptr();
    let mut src_ptr = src.as_ptr();
    let mut len = dst.len();
    let blocks16 = len >> 4;
    if blocks16 > 0 {
        // SAFETY: `dst_ptr` and `src_ptr` are non-overlapping slices of at least
        // `blocks16 * 16` `[f16; 4]` pixels (`blocks16 * 128` bytes).
        unsafe {
            std::arch::asm!(
                "2:",
                "ldp q0, q1, [{src}], #32",
                "ldp q2, q3, [{src}], #32",
                "stnp q0, q1, [{dst}]",
                "stnp q2, q3, [{dst}, #32]",
                "ldp q0, q1, [{src}], #32",
                "ldp q2, q3, [{src}], #32",
                "stnp q0, q1, [{dst}, #64]",
                "stnp q2, q3, [{dst}, #96]",
                "add {dst}, {dst}, #128",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                src = inout(reg) src_ptr,
                dst = inout(reg) dst_ptr,
                n = inout(reg) blocks16 => _,
                out("v0") _,
                out("v1") _,
                out("v2") _,
                out("v3") _,
                options(nostack),
            );
        }
        len &= 15;
    }
    if len >= 8 {
        // SAFETY: `dst_ptr` and `src_ptr` hold at least 8 `[f16; 4]` pixels (64 bytes).
        unsafe {
            std::arch::asm!(
                "ldp q0, q1, [{src}], #32",
                "ldp q2, q3, [{src}], #32",
                "stnp q0, q1, [{dst}]",
                "stnp q2, q3, [{dst}, #32]",
                src = inout(reg) src_ptr,
                dst = inout(reg) dst_ptr,
                out("v0") _,
                out("v1") _,
                out("v2") _,
                out("v3") _,
                options(nostack),
            );
        }
        // SAFETY: advanced past 8 pixels.
        unsafe {
            dst_ptr = dst_ptr.add(8);
        }
        len -= 8;
    }
    for i in 0..len {
        // SAFETY: `i < len` stays within `src` and `dst`.
        unsafe {
            dst_ptr.add(i).write(src_ptr.add(i).read());
        }
    }
}

/// Initializes an uninitialized stack row slice of `[half::f16; 4]` with
/// `color` using cached NEON stores and returns the initialized mutable slice.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn init_f16_row(
    buf: &mut [std::mem::MaybeUninit<[half::f16; 4]>],
    color: [half::f16; 4],
) -> &mut [[half::f16; 4]] {
    let mut dst_ptr = buf.as_mut_ptr().cast::<[half::f16; 4]>();
    let mut len = buf.len();
    let blocks16 = len >> 4;
    if blocks16 > 0 {
        // SAFETY: `dst_ptr` points to `blocks16 * 16` writable `[f16; 4]` slots.
        unsafe {
            std::arch::asm!(
                "ld1r {{v0.2d}}, [{col}]",
                "2:",
                "stp q0, q0, [{dst}]",
                "stp q0, q0, [{dst}, #32]",
                "stp q0, q0, [{dst}, #64]",
                "stp q0, q0, [{dst}, #96]",
                "add {dst}, {dst}, #128",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                col = in(reg) color.as_ptr(),
                dst = inout(reg) dst_ptr,
                n = inout(reg) blocks16 => _,
                out("v0") _,
                options(nostack),
            );
        }
        len &= 15;
    }
    let quads = len >> 2;
    if quads > 0 {
        // SAFETY: `dst_ptr` points to `quads * 4` writable `[f16; 4]` slots.
        unsafe {
            std::arch::asm!(
                "ld1r {{v0.2d}}, [{col}]",
                "2:",
                "stp q0, q0, [{dst}], #32",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                col = in(reg) color.as_ptr(),
                dst = inout(reg) dst_ptr,
                n = inout(reg) quads => _,
                out("v0") _,
                options(nostack),
            );
        }
        len &= 3;
    }
    for i in 0..len {
        // SAFETY: `i < len` stays within `buf`.
        unsafe {
            dst_ptr.add(i).write(color);
        }
    }
    // SAFETY: every element in `buf` was written above.
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<[half::f16; 4]>(), buf.len()) }
}

/// Copies a short glyph coverage row inline without a libc `memcpy` call.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn copy_cov_inline(dst: &mut [u8], src: &[u8]) {
    let n = dst.len();
    let s = src.as_ptr();
    let d = dst.as_mut_ptr();
    if n <= 16 {
        if n >= 8 {
            // SAFETY: `n >= 8`, both buffers have length `n`, non-overlapping.
            unsafe {
                d.cast::<u64>()
                    .write_unaligned(s.cast::<u64>().read_unaligned());
                d.add(n - 8)
                    .cast::<u64>()
                    .write_unaligned(s.add(n - 8).cast::<u64>().read_unaligned());
            }
        } else if n >= 4 {
            // SAFETY: `n >= 4`, both buffers have length `n`, non-overlapping.
            unsafe {
                d.cast::<u32>()
                    .write_unaligned(s.cast::<u32>().read_unaligned());
                d.add(n - 4)
                    .cast::<u32>()
                    .write_unaligned(s.add(n - 4).cast::<u32>().read_unaligned());
            }
        } else if n >= 2 {
            // SAFETY: `n >= 2`, both buffers have length `n`, non-overlapping.
            unsafe {
                d.cast::<u16>()
                    .write_unaligned(s.cast::<u16>().read_unaligned());
                d.add(n - 1).write(s.add(n - 1).read());
            }
        } else if n == 1 {
            // SAFETY: `n == 1`.
            unsafe {
                *d = *s;
            }
        }
    } else if n <= 32 {
        // SAFETY: `n >= 17`, both buffers have length `n`, non-overlapping.
        unsafe {
            d.cast::<u128>()
                .write_unaligned(s.cast::<u128>().read_unaligned());
            d.add(n - 16)
                .cast::<u128>()
                .write_unaligned(s.add(n - 16).cast::<u128>().read_unaligned());
        }
    } else {
        dst.copy_from_slice(src);
    }
}

/// Composes an 8-bit glyph coverage span `src` over `dst` using exact opaque
/// Porter-Duff source-over (`255 - round((255 - s) * (255 - d) / 255)`).
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn compose_cov_u8_over(dst: &mut [u8], src: &[u8]) {
    let mut len = dst.len();
    let mut dptr = dst.as_mut_ptr();
    let mut sptr = src.as_ptr();
    if len >= 16 {
        let n16 = len >> 4;
        // SAFETY: `dptr` and `sptr` hold at least `n16 * 16` non-overlapping bytes.
        unsafe {
            std::arch::asm!(
                "movi v7.8h, #128",
                "2:",
                "ldr q0, [{s}], #16",
                "ldr q1, [{d}]",
                "mvn v0.16b, v0.16b",
                "mvn v1.16b, v1.16b",
                "umull  v2.8h, v0.8b,  v1.8b",
                "umull2 v3.8h, v0.16b, v1.16b",
                "add v2.8h, v2.8h, v7.8h",
                "add v3.8h, v3.8h, v7.8h",
                "usra v2.8h, v2.8h, #8",
                "usra v3.8h, v3.8h, #8",
                "shrn  v0.8b,  v2.8h, #8",
                "shrn2 v0.16b, v3.8h, #8",
                "mvn v0.16b, v0.16b",
                "str q0, [{d}], #16",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                s = inout(reg) sptr,
                d = inout(reg) dptr,
                n = inout(reg) n16 => _,
                out("v0") _,
                out("v1") _,
                out("v2") _,
                out("v3") _,
                out("v7") _,
                options(nostack),
            );
        }
        len &= 15;
    }
    if len >= 8 {
        // SAFETY: `dptr` and `sptr` hold at least 8 non-overlapping bytes.
        unsafe {
            std::arch::asm!(
                "movi v7.8h, #128",
                "ldr d0, [{s}], #8",
                "ldr d1, [{d}]",
                "mvn v0.8b, v0.8b",
                "mvn v1.8b, v1.8b",
                "umull v2.8h, v0.8b, v1.8b",
                "add v2.8h, v2.8h, v7.8h",
                "usra v2.8h, v2.8h, #8",
                "shrn v0.8b, v2.8h, #8",
                "mvn v0.8b, v0.8b",
                "str d0, [{d}], #8",
                s = inout(reg) sptr,
                d = inout(reg) dptr,
                out("v0") _,
                out("v1") _,
                out("v2") _,
                out("v7") _,
                options(nostack),
            );
        }
        len -= 8;
    }
    for i in 0..len {
        // SAFETY: `i < len` stays within `src` and `dst`.
        unsafe {
            let s = *sptr.add(i);
            if s != 0 {
                let d = *dptr.add(i);
                let x = u32::from(255 - s) * u32::from(255 - d) + 128;
                #[expect(clippy::cast_possible_truncation, reason = "result is in 0..=255")]
                let out = 255 - ((x + (x >> 8)) >> 8) as u8;
                *dptr.add(i) = out;
            }
        }
    }
}

/// Streams an 8-bit coverage row into linear `f16` framebuffer storage through
/// an aligned 256-entry `u64` LUT in a single pipelined pass using cached
/// 64-byte `stp` stores (hoisted `ld1r` for zero chunks, stall-free `ubfx`/
/// `ldr`/`stp` scheduling for occupied chunks), clearing every non-zero `cov`
/// block inline so the per-worker coverage band stays zeroed across bands.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn flush_cov_row_f16(
    cov: &mut [u8],
    out_row: &mut [[half::f16; 4]],
    lut: &[u64; 256],
    empty_f16: [half::f16; 4],
    rx0: usize,
    rx1: usize,
) {
    let span_w = cov.len();
    let a0 = rx0 & !7;
    let a1 = rx1.next_multiple_of(8).min(span_w);
    if a0 > 0 {
        fill_f16_span(&mut out_row[..a0], empty_f16);
    }
    if a1 < span_w {
        fill_f16_span(&mut out_row[a1..], empty_f16);
    }
    let mid_cov = &mut cov[a0..a1];
    let mid_out = &mut out_row[a0..a1];
    let blocks8 = mid_cov.len() >> 3;
    if blocks8 > 0 {
        let cov_ptr = mid_cov.as_mut_ptr();
        let dst_ptr = mid_out.as_mut_ptr();
        let lut_ptr = lut.as_ptr();
        // SAFETY: `cov_ptr` holds `blocks8 * 8` readable/writable bytes, `dst_ptr`
        // holds `blocks8 * 8` writable `[f16; 4]` pixels (64 bytes per block), and
        // `lut_ptr` points to 256 readable `u64` entries with `lut[0]` == `empty_f16`.
        unsafe {
            std::arch::asm!(
                "ld1r {{v0.2d}}, [{lut}]",
                "2:",
                "ldr {pack}, [{cov}], #8",
                "cbz {pack}, 3f",
                "str xzr, [{cov}, #-8]",
                "and  {t0}, {pack}, #0xff",
                "ubfx {t1}, {pack}, #8, #8",
                "ldr  {p0}, [{lut}, {t0}, lsl #3]",
                "ldr  {p1}, [{lut}, {t1}, lsl #3]",
                "ubfx {t0}, {pack}, #16, #8",
                "ubfx {t1}, {pack}, #24, #8",
                "stp  {p0}, {p1}, [{dst}]",
                "ldr  {p0}, [{lut}, {t0}, lsl #3]",
                "ldr  {p1}, [{lut}, {t1}, lsl #3]",
                "ubfx {t0}, {pack}, #32, #8",
                "ubfx {t1}, {pack}, #40, #8",
                "stp  {p0}, {p1}, [{dst}, #16]",
                "ldr  {p0}, [{lut}, {t0}, lsl #3]",
                "ldr  {p1}, [{lut}, {t1}, lsl #3]",
                "ubfx {t0}, {pack}, #48, #8",
                "lsr  {t1}, {pack}, #56",
                "stp  {p0}, {p1}, [{dst}, #32]",
                "ldr  {p0}, [{lut}, {t0}, lsl #3]",
                "ldr  {p1}, [{lut}, {t1}, lsl #3]",
                "stp  {p0}, {p1}, [{dst}, #48]",
                "add  {dst}, {dst}, #64",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                "b    4f",
                "3:",
                "stp  q0, q0, [{dst}]",
                "stp  q0, q0, [{dst}, #32]",
                "add  {dst}, {dst}, #64",
                "subs {n}, {n}, #1",
                "b.ne 2b",
                "4:",
                cov = inout(reg) cov_ptr => _,
                dst = inout(reg) dst_ptr => _,
                lut = in(reg) lut_ptr,
                n = inout(reg) blocks8 => _,
                pack = out(reg) _,
                t0 = out(reg) _,
                t1 = out(reg) _,
                p0 = out(reg) _,
                p1 = out(reg) _,
                out("v0") _,
                options(nostack),
            );
        }
    }
    let done = blocks8 << 3;
    for (c, d) in mid_cov[done..].iter_mut().zip(mid_out[done..].iter_mut()) {
        let cov_val = *c;
        *c = 0;
        let bits = lut[usize::from(cov_val)];
        #[expect(
            clippy::cast_possible_truncation,
            reason = "extracting packed f16 lanes"
        )]
        {
            *d = [
                half::f16::from_bits(bits as u16),
                half::f16::from_bits((bits >> 16) as u16),
                half::f16::from_bits((bits >> 32) as u16),
                half::f16::from_bits((bits >> 48) as u16),
            ];
        }
    }
}

/// Blits one row of a disjoint glyph mask into an L1-hot row slice via `lut`.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
#[inline]
fn blit_glyph_row_f16_lut(cov: &[u8], dst_row: &mut [[half::f16; 4]], lut: &[[half::f16; 4]; 256]) {
    let solid = lut[255];
    let (cov_chunks, cov_rem) = cov.as_chunks::<4>();
    let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<4>();
    for (&cc, dd) in cov_chunks.iter().zip(dst_chunks.iter_mut()) {
        let pack = u32::from_ne_bytes(cc);
        if pack == 0 {
            continue;
        }
        if pack == u32::MAX {
            *dd = [solid; 4];
            continue;
        }
        *dd = [
            lut[usize::from(cc[0])],
            lut[usize::from(cc[1])],
            lut[usize::from(cc[2])],
            lut[usize::from(cc[3])],
        ];
    }
    for (&c, d) in cov_rem.iter().zip(dst_rem.iter_mut()) {
        if c != 0 {
            *d = lut[usize::from(c)];
        }
    }
}

/// Attempts read-free LUT shading for a glyph-only band whose glyph runs have
/// mutually disjoint bounding boxes. Within each run, glyphs strictly separated
/// from all preceding and following glyphs write directly via the 256-entry LUT
/// without reading the framebuffer, while any kerned/overlapping glyphs fall
/// back to exact read-modify-write blending.
#[expect(
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped clip coordinates are non-negative and fit i64; exact 1.0 enables direct stores"
)]
#[cfg_attr(
    all(target_arch = "aarch64", not(target_vendor = "apple")),
    expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::items_after_statements,
        reason = "band glyph coordinates fit u8/u16/i32 on bounded surfaces (w <= 2048, bh <= BAND_H)"
    )
)]
fn try_shade_disjoint_glyphs_f16(
    level: fearless_simd::Level,
    items: &[Item],
    indices: impl Iterator<Item = usize>,
    out_slice: &mut [[half::f16; 4]],
    w: usize,
    y0: usize,
    empty_f16: [half::f16; 4],
    clear_x: (usize, usize),
    clear_rows: u16,
    scratch: &mut Scratch,
) -> bool {
    let mut run_ids_buf = [std::mem::MaybeUninit::<usize>::uninit(); 32];
    let mut run_boxes_buf = [std::mem::MaybeUninit::<crate::render::lower::DrawBox>::uninit(); 32];
    let mut count = 0usize;
    let mut all_separated = true;
    for idx in indices {
        if count == run_ids_buf.len() {
            return false;
        }
        let Item::GlyphRun {
            bbox,
            paint: PaintData::Solid(_),
            clip,
            ..
        } = &items[idx]
        else {
            return false;
        };
        if !matches!(clip.as_deref(), None | Some(ClipMask::Rect(_))) {
            return false;
        }
        if all_separated {
            // SAFETY: `run_boxes_buf[..count]` was initialized in earlier iterations.
            let prev_boxes = unsafe {
                std::slice::from_raw_parts(
                    run_boxes_buf
                        .as_ptr()
                        .cast::<crate::render::lower::DrawBox>(),
                    count,
                )
            };
            for prev in prev_boxes {
                let separated = bbox.x1 <= prev.x0
                    || prev.x1 <= bbox.x0
                    || bbox.y1 <= prev.y0
                    || prev.y1 <= bbox.y0;
                if !separated {
                    all_separated = false;
                    break;
                }
            }
        }
        run_ids_buf[count].write(idx);
        run_boxes_buf[count].write(*bbox);
        count += 1;
    }
    // SAFETY: `run_ids_buf[..count]` was initialized in the loop above.
    let run_ids =
        unsafe { std::slice::from_raw_parts(run_ids_buf.as_ptr().cast::<usize>(), count) };
    let bh = out_slice.len() / w;
    // On non-Apple aarch64 where the full f16 framebuffer exceeds L2/L3 cache,
    // compose same-colour opaque glyph runs (including overlapping runs) in a
    // zero-maintained 16 KiB L1-hot 8-bit coverage band and stream out with
    // cached 64-byte `stp` stores, eliminating read-modify-write FP blending.
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    if count > 0 && w <= 2048 && bh <= BAND_H && clear_x.0 < clear_x.1 {
        let a0 = (clear_x.0 & !7).min(w);
        let a1 = clear_x.1.next_multiple_of(8).min(w);
        let first_color = match &items[run_ids[0]] {
            Item::GlyphRun {
                paint: PaintData::Solid(c),
                ..
            } => *c,
            _ => unreachable!("validated above"),
        };
        let same_color = run_ids[1..count].iter().all(|&idx| {
            matches!(
                &items[idx],
                Item::GlyphRun {
                    paint: PaintData::Solid(c),
                    ..
                } if c.map(f32::to_bits) == first_color.map(f32::to_bits)
            )
        });
        if same_color && a0 < a1 {
            let span_w = a1 - a0;
            if first_color[3] == 1.0 && span_w <= 1024 {
                let cov_band = scratch
                    .buffers
                    .cov_band
                    .get_or_insert_with(|| Box::new([0u8; BAND_H * 1024]));
                let cov_ptr = cov_band.as_mut_ptr();
                let mut row_mask = 0u16;
                let mut row_min_x = [u16::MAX; BAND_H];
                let mut row_max_x = [0u16; BAND_H];
                let mut cov_overflow = false;
                'cov_collect: for &idx in &run_ids[..count] {
                    let Item::GlyphRun {
                        glyphs,
                        masks,
                        clip,
                        ..
                    } = &items[idx]
                    else {
                        unreachable!("validated above");
                    };
                    let (mut cx0, mut cx1, mut cy0, mut cy1) = (0usize, w, 0usize, bh);
                    if let Some(ClipMask::Rect(rect)) = clip.as_deref() {
                        cx0 = cx0.max(rect.x0.max(0) as usize);
                        cx1 = cx1.min(rect.x1.max(0) as usize);
                        cy0 = cy0.max((rect.y0.max(0) as usize).saturating_sub(y0));
                        cy1 = cy1.min((rect.y1.max(0) as usize).saturating_sub(y0));
                    }
                    if cx0 >= cx1 || cy0 >= cy1 {
                        continue;
                    }
                    let y_start = y0 + cy0;
                    let y_end = y0 + cy1;
                    for g in glyphs.iter() {
                        let gy0 = usize::from(g.y0);
                        let gy1 = usize::from(g.y1);
                        if gy1 <= y_start || gy0 >= y_end {
                            continue;
                        }
                        let mask = masks.get(g.slot);
                        let mx0 = g.x + mask.left;
                        let mx1_i = i64::from(mx0) + i64::from(mask.w);
                        let x_lo = usize::try_from(mx0.max(0)).unwrap_or(0).max(cx0);
                        let x_hi = usize::try_from(mx1_i.max(0)).unwrap_or(0).min(cx1);
                        if x_lo >= x_hi {
                            continue;
                        }
                        if x_lo < a0 || x_hi > a1 {
                            cov_overflow = true;
                            break 'cov_collect;
                        }
                        let y_lo = gy0.max(y_start) - y0;
                        let y_hi = gy1.min(y_end) - y0;
                        let gx0 = x_lo - a0;
                        let gx1 = x_hi - a0;
                        let gx0_u16 = gx0 as u16;
                        let gx1_u16 = gx1 as u16;
                        let span_len = gx1 - gx0;
                        let mw = mask.w as usize;
                        let my0 = g.y + mask.top;
                        let m_x_off = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
                        let mut m_row =
                            usize::try_from((y0 + y_lo) as i32 - my0).unwrap_or(0) * mw + m_x_off;
                        let last_end = m_row + (y_hi - y_lo - 1) * mw + span_len;
                        let cov_slice = &mask.cov[..last_end];
                        row_mask |= ((1u32 << y_hi) - (1u32 << y_lo)) as u16;
                        for ry in y_lo..y_hi {
                            // SAFETY: `ry * span_w + gx1 <= BAND_H * 1024`.
                            let dst = unsafe {
                                std::slice::from_raw_parts_mut(
                                    cov_ptr.add(ry * span_w + gx0),
                                    span_len,
                                )
                            };
                            let src = &cov_slice[m_row..m_row + span_len];
                            if gx0_u16 >= row_max_x[ry] || gx1_u16 <= row_min_x[ry] {
                                copy_cov_inline(dst, src);
                            } else {
                                compose_cov_u8_over(dst, src);
                            }
                            row_min_x[ry] = row_min_x[ry].min(gx0_u16);
                            row_max_x[ry] = row_max_x[ry].max(gx1_u16);
                            m_row += mw;
                        }
                    }
                }
                if !cov_overflow {
                    let lut = GlyphLut::get_or_build_u64(
                        &mut scratch.buffers.glyph_lut,
                        first_color,
                        empty_f16,
                    );
                    let dirty_rows = clear_rows | row_mask;
                    for y in 0..bh {
                        let bit = 1u16 << y;
                        if (dirty_rows & bit) == 0 {
                            continue;
                        }
                        let out_row = &mut out_slice[y * w + a0..y * w + a1];
                        if (row_mask & bit) == 0 {
                            fill_f16_span(out_row, empty_f16);
                            continue;
                        }
                        // SAFETY: `y < bh <= BAND_H` and `span_w <= 1024`; `cov_band` is disjoint from `lut`.
                        let cov_row = unsafe {
                            std::slice::from_raw_parts_mut(cov_ptr.add(y * span_w), span_w)
                        };
                        flush_cov_row_f16(
                            cov_row,
                            out_row,
                            lut,
                            empty_f16,
                            usize::from(row_min_x[y]),
                            usize::from(row_max_x[y]),
                        );
                    }
                    return true;
                }
                // Restore zero invariant on the rare overflow fallback path.
                let mut m = u32::from(row_mask);
                while m != 0 {
                    let y = m.trailing_zeros() as usize;
                    m &= m - 1;
                    let lo = usize::from(row_min_x[y]);
                    let hi = usize::from(row_max_x[y]);
                    if lo < hi {
                        cov_band[y * span_w + lo..y * span_w + hi].fill(0);
                    }
                }
            }
            if !all_separated {
                return false;
            }
            struct BandGlyph<'a> {
                mask: &'a crate::render::glyph::GlyphMask,
                x_lo: u16,
                x_hi: u16,
                y_lo: u8,
                y_hi: u8,
                m_lo: u16,
                my0: i32,
                disjoint: bool,
            }
            const MAX_BAND_GLYPHS: usize = 160;
            let mut active: [std::mem::MaybeUninit<BandGlyph<'_>>; MAX_BAND_GLYPHS] =
                [const { std::mem::MaybeUninit::uninit() }; MAX_BAND_GLYPHS];
            let mut n_active = 0usize;
            let mut row_mask = 0u16;
            let mut overflow = false;
            'collect: for &idx in &run_ids[..count] {
                let Item::GlyphRun {
                    glyphs,
                    masks,
                    clip,
                    ..
                } = &items[idx]
                else {
                    unreachable!("validated above");
                };
                let (mut cx0, mut cx1, mut cy0, mut cy1) = (0usize, w, 0usize, bh);
                if let Some(ClipMask::Rect(rect)) = clip.as_deref() {
                    cx0 = cx0.max(rect.x0.max(0) as usize);
                    cx1 = cx1.min(rect.x1.max(0) as usize);
                    cy0 = cy0.max((rect.y0.max(0) as usize).saturating_sub(y0));
                    cy1 = cy1.min((rect.y1.max(0) as usize).saturating_sub(y0));
                }
                if cx0 >= cx1 || cy0 >= cy1 {
                    continue;
                }
                let y_start = y0 + cy0;
                let y_end = y0 + cy1;
                let mut row_min_x = [i64::MAX; BAND_H];
                let mut row_max_x = [i64::MIN; BAND_H];
                for g in glyphs.iter() {
                    let gy0 = usize::from(g.y0);
                    let gy1 = usize::from(g.y1);
                    if gy1 <= y_start || gy0 >= y_end {
                        continue;
                    }
                    let mask = masks.get(g.slot);
                    let my0 = g.y + mask.top;
                    let mx0 = g.x + mask.left;
                    let mx0_i = i64::from(mx0);
                    let mx1_i = mx0_i + i64::from(mask.w);
                    let x_lo = usize::try_from(mx0.max(0)).unwrap_or(0).max(cx0);
                    let x_hi = usize::try_from(mx1_i.max(0)).unwrap_or(0).min(cx1);
                    if x_lo >= x_hi {
                        continue;
                    }
                    if x_lo < a0 || x_hi > a1 || n_active == MAX_BAND_GLYPHS {
                        overflow = true;
                        break 'collect;
                    }
                    let y_lo = gy0.max(y_start) - y0;
                    let y_hi = gy1.min(y_end) - y0;
                    let mut disjoint = true;
                    for ry in y_lo..y_hi {
                        if mx0_i < row_max_x[ry] && mx1_i > row_min_x[ry] {
                            disjoint = false;
                        }
                        row_min_x[ry] = row_min_x[ry].min(mx0_i);
                        row_max_x[ry] = row_max_x[ry].max(mx1_i);
                    }
                    row_mask |= ((1u32 << y_hi) - (1u32 << y_lo)) as u16;
                    active[n_active].write(BandGlyph {
                        mask,
                        x_lo: x_lo as u16,
                        x_hi: x_hi as u16,
                        y_lo: y_lo as u8,
                        y_hi: y_hi as u8,
                        m_lo: usize::try_from(x_lo as i32 - mx0).unwrap_or(0) as u16,
                        my0,
                        disjoint,
                    });
                    n_active += 1;
                }
            }
            if !overflow {
                // SAFETY: `active[..n_active]` was initialized above.
                let active_glyphs = unsafe {
                    std::slice::from_raw_parts(active.as_ptr().cast::<BandGlyph<'_>>(), n_active)
                };
                let lut =
                    GlyphLut::get_or_build(&mut scratch.buffers.glyph_lut, first_color, empty_f16);
                let span_w = a1 - a0;
                let mut row_storage = [std::mem::MaybeUninit::<[half::f16; 4]>::uninit(); 2048];
                let dirty_rows = clear_rows | row_mask;
                cherenkov_simd::dispatch!(level, simd => {
                    const INV_255: f32 = 1.0 / 255.0;
                    let mut fallback = None;
                    for y in 0..bh {
                        let bit = 1u16 << y;
                        if (dirty_rows & bit) == 0 {
                            continue;
                        }
                        let out_row = &mut out_slice[y * w + a0..y * w + a1];
                        if (row_mask & bit) == 0 {
                            fill_f16_band(out_row, empty_f16);
                            continue;
                        }
                        let row = init_f16_row(&mut row_storage[..span_w], empty_f16);
                        let py = (y0 + y) as i32;
                        for g in active_glyphs {
                            if y < usize::from(g.y_lo) || y >= usize::from(g.y_hi) {
                                continue;
                            }
                            let gx0 = usize::from(g.x_lo) - a0;
                            let gx1 = usize::from(g.x_hi) - a0;
                            let span_len = gx1 - gx0;
                            let mw = g.mask.w as usize;
                            let m_row = usize::try_from(py - g.my0).unwrap_or(0) * mw
                                + usize::from(g.m_lo);
                            let cov = &g.mask.cov[m_row..m_row + span_len];
                            if g.disjoint {
                                blit_glyph_row_f16_lut(cov, &mut row[gx0..gx1], lut);
                            } else {
                                let &mut (
                                    stored_f16,
                                    ref stored_unit_arr,
                                    stored_unit,
                                    sa_unit,
                                    opaque,
                                ) = fallback.get_or_insert_with(|| {
                                    let stored = first_color;
                                    let stored_vec = f32x4::load_array(simd, stored);
                                    let stored_f16 =
                                        <[half::f16; 4] as PixelTarget>::pack_stored(stored);
                                    let stored_unit =
                                        simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                                    let stored_unit_arr = stored_unit.to_array();
                                    let sa_unit = stored[3] * INV_255;
                                    let opaque = stored[3] == 1.0;
                                    (stored_f16, stored_unit_arr, stored_unit, sa_unit, opaque)
                                });
                                let dst_row = &mut row[gx0..gx1];
                                let (cov_chunks, cov_rem) = cov.as_chunks::<4>();
                                let (dst_chunks, dst_rem) = dst_row.as_chunks_mut::<4>();
                                for (&cc, dd) in cov_chunks.iter().zip(dst_chunks.iter_mut()) {
                                    let pack = u32::from_ne_bytes(cc);
                                    if pack == 0 {
                                        continue;
                                    }
                                    if opaque && pack == u32::MAX {
                                        *dd = [stored_f16; 4];
                                        continue;
                                    }
                                    let ones = 1.0_f32;
                                    // SAFETY: `dd` is 32 bytes and `stored_unit_arr` is 16 bytes.
                                    unsafe {
                                        std::arch::asm!(
                                            "fmov s6, {pack:w}",
                                            "uxtl v6.8h, v6.8b",
                                            "uxtl v6.4s, v6.4h",
                                            "ucvtf v6.4s, v6.4s",
                                            "dup v7.4s, {ones:v}.s[0]",
                                            "dup v2.4s, {sau:v}.s[0]",
                                            "fmls v7.4s, v6.4s, v2.4s",
                                            "ldp q0, q1, [{dst}]",
                                            "ldr q2, [{su}]",
                                            "fcvtl  v3.4s, v0.4h",
                                            "fcvtl2 v4.4s, v0.8h",
                                            "fcvtl  v5.4s, v1.4h",
                                            "fcvtl2 v0.4s, v1.8h",
                                            "fmul v3.4s, v3.4s, v7.s[0]",
                                            "fmul v4.4s, v4.4s, v7.s[1]",
                                            "fmul v5.4s, v5.4s, v7.s[2]",
                                            "fmul v0.4s, v0.4s, v7.s[3]",
                                            "fmla v3.4s, v2.4s, v6.s[0]",
                                            "fmla v4.4s, v2.4s, v6.s[1]",
                                            "fmla v5.4s, v2.4s, v6.s[2]",
                                            "fmla v0.4s, v2.4s, v6.s[3]",
                                            "fcvtn  v1.4h, v3.4s",
                                            "fcvtn2 v1.8h, v4.4s",
                                            "fcvtn  v3.4h, v5.4s",
                                            "fcvtn2 v3.8h, v0.4s",
                                            "stp q1, q3, [{dst}]",
                                            dst = in(reg) dd.as_mut_ptr(),
                                            su = in(reg) stored_unit_arr.as_ptr(),
                                            pack = in(reg) pack,
                                            ones = in(vreg) ones,
                                            sau = in(vreg) sa_unit,
                                            out("v0") _,
                                            out("v1") _,
                                            out("v2") _,
                                            out("v3") _,
                                            out("v4") _,
                                            out("v5") _,
                                            out("v6") _,
                                            out("v7") _,
                                            options(nostack),
                                        );
                                    }
                                }
                                for (&c, d) in cov_rem.iter().zip(dst_rem.iter_mut()) {
                                    if c != 0 {
                                        if opaque && c == 255 {
                                            *d = stored_f16;
                                        } else {
                                            d.blend_one(
                                                simd,
                                                stored_f16,
                                                stored_unit_arr,
                                                stored_unit,
                                                sa_unit,
                                                false,
                                                f32::from(c),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        copy_f16_nt(out_row, row);
                    }
                });
                return true;
            }
        }
    }
    if !all_separated {
        return false;
    }
    clear_band_x(
        out_slice, w, empty_f16, clear_x.0, clear_x.1, clear_rows, true,
    );
    cherenkov_simd::dispatch!(level, simd => {
        const INV_255: f32 = 1.0 / 255.0;
        for &idx in &run_ids[..count] {
            let Item::GlyphRun {
                glyphs,
                masks,
                paint: PaintData::Solid(color),
                clip,
                ..
            } = &items[idx]
            else {
                unreachable!("validated above");
            };
            let (mut cx0, mut cx1, mut cy0, mut cy1) = (0usize, w, 0usize, bh);
            if let Some(ClipMask::Rect(rect)) = clip.as_deref() {
                cx0 = cx0.max(rect.x0.max(0) as usize);
                cx1 = cx1.min(rect.x1.max(0) as usize);
                cy0 = cy0.max((rect.y0.max(0) as usize).saturating_sub(y0));
                cy1 = cy1.min((rect.y1.max(0) as usize).saturating_sub(y0));
            }
            if cx0 >= cx1 || cy0 >= cy1 {
                continue;
            }
            let lut = GlyphLut::get_or_build(&mut scratch.buffers.glyph_lut, *color, empty_f16);
            let y_start = y0 + cy0;
            let y_end = y0 + cy1;
            let mut min_x0 = i64::MAX;
            let mut max_x1 = i64::MIN;
            let mut fallback = None;
            for g in glyphs.iter() {
                if usize::from(g.y1) <= y_start || usize::from(g.y0) >= y_end {
                    continue;
                }
                let mask = masks.get(g.slot);
                let mx0 = i64::from(g.x) + i64::from(mask.left);
                let mx1 = mx0 + i64::from(mask.w);
                if mx0 >= max_x1 || mx1 <= min_x0 {
                    blend_glyph_mask_f16_lut(
                        mask,
                        g.x,
                        g.y,
                        out_slice,
                        w,
                        y0,
                        (cx0, cx1, cy0, cy1),
                        lut,
                    );
                } else {
                    let &mut (stored_f16, ref stored_unit_arr, stored_unit, sa_unit, opaque) =
                        fallback.get_or_insert_with(|| {
                            let stored = *color;
                            let stored_vec = f32x4::load_array(simd, stored);
                            let stored_f16 = <[half::f16; 4] as PixelTarget>::pack_stored(stored);
                            let stored_unit =
                                simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                            let stored_unit_arr = stored_unit.to_array();
                            let sa_unit = stored[3] * INV_255;
                            let opaque = stored[3] == 1.0;
                            (stored_f16, stored_unit_arr, stored_unit, sa_unit, opaque)
                        });
                    blend_glyph_mask_f16(
                        simd,
                        mask,
                        g.x,
                        g.y,
                        out_slice,
                        w,
                        y0,
                        (cx0, cx1, cy0, cy1),
                        stored_f16,
                        stored_unit_arr,
                        stored_unit,
                        sa_unit,
                        opaque,
                    );
                }
                min_x0 = min_x0.min(mx0);
                max_x1 = max_x1.max(mx1);
            }
        }
    });
    true
}

/// Guaranteed 100%-opaque band-local inner rectangle `(oy0, oy1, ox0, ox1)` and
/// linear `f32` colour written by `item`, when `item` is an opaque
/// (`alpha == 1.0`) solid `Rect` or `RoundedRect` with at most a rect clip.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "clamped surface/band coordinates fit usize/f32; exact 1.0 identifies opaque fills"
)]
fn opaque_inner_rect(
    item: &Item,
    w: usize,
    y0: usize,
    bh: usize,
) -> Option<(usize, usize, usize, usize, [f32; 4])> {
    let clamp_clip = |clip: Option<&ClipMask>,
                      oy0: &mut usize,
                      oy1: &mut usize,
                      ox0: &mut usize,
                      ox1: &mut usize|
     -> bool {
        match clip {
            None => true,
            Some(ClipMask::Rect(r)) => {
                *ox0 = (*ox0).max(r.x0.max(0) as usize).min(w);
                *ox1 = (*ox1).min(r.x1.max(0) as usize);
                *oy0 = (*oy0).max((r.y0.max(0) as usize).saturating_sub(y0));
                *oy1 = (*oy1).min((r.y1.max(0) as usize).saturating_sub(y0));
                true
            }
            Some(_) => false,
        }
    };
    match item {
        Item::Rect {
            rect,
            paint: PaintData::Solid(color),
            clip,
        } if color[3] == 1.0 => {
            let mut oy0 = (rect[1].ceil().max(0.0) as usize).clamp(y0, y0 + bh) - y0;
            let mut oy1 = (rect[3].floor().max(0.0) as usize).clamp(y0, y0 + bh) - y0;
            let mut ox0 = (rect[0].ceil().max(0.0) as usize).min(w);
            let mut ox1 = (rect[2].floor().max(0.0) as usize).min(w);
            if !clamp_clip(clip.as_deref(), &mut oy0, &mut oy1, &mut ox0, &mut ox1) {
                return None;
            }
            (oy0 < oy1 && ox0 < ox1).then_some((oy0, oy1, ox0, ox1, *color))
        }
        Item::RoundedRect {
            rect,
            radii,
            color,
            clip,
            ..
        } if color[3] == 1.0 => {
            let mut oy0 = (rect[1].ceil().max(0.0) as usize).clamp(y0, y0 + bh) - y0;
            let mut oy1 = (rect[3].floor().max(0.0) as usize).clamp(y0, y0 + bh) - y0;
            if oy0 >= oy1 {
                return None;
            }
            let top_straight = rect[1] + radii[0].max(radii[1]);
            let bot_straight = rect[3] - radii[2].max(radii[3]);
            let (ox0_f, ox1_f) =
                if (y0 + oy0) as f32 >= top_straight && (y0 + oy1) as f32 <= bot_straight {
                    (rect[0], rect[2])
                } else {
                    (
                        rect[0] + radii[0].max(radii[3]),
                        rect[2] - radii[1].max(radii[2]),
                    )
                };
            let mut ox0 = (ox0_f.ceil().max(0.0) as usize).min(w);
            let mut ox1 = (ox1_f.floor().max(0.0) as usize).min(w);
            if !clamp_clip(clip.as_deref(), &mut oy0, &mut oy1, &mut ox0, &mut ox1) {
                return None;
            }
            (oy0 < oy1 && ox0 < ox1).then_some((oy0, oy1, ox0, ox1, *color))
        }
        _ => None,
    }
}

/// Conservative surface-space `(x0, x1, y0, y1)` touched by a direct-`f16` item.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "clamped surface coordinates fit usize/i64"
)]
fn direct_item_bounds(item: &Item, w: usize, h: usize) -> (usize, usize, usize, usize) {
    match item {
        Item::Draw { bbox, .. }
        | Item::Ellipse { bbox, .. }
        | Item::RoundedRect { bbox, .. }
        | Item::Capsule { bbox, .. }
        | Item::ConvexPoly { bbox, .. }
        | Item::Polyline { bbox, .. }
        | Item::LongPolyline { bbox, .. }
        | Item::GlyphRun { bbox, .. } => (
            usize::from(bbox.x0).min(w),
            usize::from(bbox.x1).min(w),
            usize::from(bbox.y0).min(h),
            usize::from(bbox.y1).min(h),
        ),
        Item::Rect { rect, .. } => (
            (rect[0].floor().max(0.0) as usize).min(w),
            (rect[2].ceil().max(0.0) as usize).min(w),
            (rect[1].floor().max(0.0) as usize).min(h),
            (rect[3].ceil().max(0.0) as usize).min(h),
        ),
        Item::Shadow { bbox, .. } => (
            (bbox.x0.max(0) as usize).min(w),
            (bbox.x1.max(0) as usize).min(w),
            (bbox.y0.max(0) as usize).min(h),
            (bbox.y1.max(0) as usize).min(h),
        ),
        Item::Glyph { mask, x, y, .. } => mask.get().map_or((0, w, 0, h), |m| {
            let x0 = (i64::from(*x) + i64::from(m.left)).clamp(0, w as i64) as usize;
            let x1 =
                (i64::from(*x) + i64::from(m.left) + i64::from(m.w)).clamp(0, w as i64) as usize;
            let y0 = (i64::from(*y) + i64::from(m.top)).clamp(0, h as i64) as usize;
            let y1 =
                (i64::from(*y) + i64::from(m.top) + i64::from(m.h)).clamp(0, h as i64) as usize;
            (x0, x1, y0, y1)
        }),
        _ => (0, w, 0, h),
    }
}

/// Blends a band consisting exclusively of solid-colour direct-`f16` items
/// (with optional rect clips) directly onto `out_slice` in linear `f16`
/// storage, avoiding full-band `f32` clearing and `store_f16` conversion
/// while blending every covered pixel in full `f32` precision.
#[expect(
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "coordinates and band dimensions fit usize; exact 1.0 enables direct stores"
)]
fn shade_direct_f16(
    level: fearless_simd::Level,
    items: &[Item],
    indices: impl Iterator<Item = usize> + Clone,
    out_slice: &mut [[half::f16; 4]],
    w: usize,
    y0: usize,
    empty_color: [f32; 4],
    empty_f16: [half::f16; 4],
    clear_x: (usize, usize),
    clear_rows: u16,
    has_occluder: bool,
    scratch: &mut Scratch,
) {
    type BandOcc = (usize, usize, usize, usize, usize, [f32; 4]);
    let bh = out_slice.len() / w;
    // Track opaque solid Rect/RoundedRect fills in this band only when the band
    // index flagged a rounded card or wide opaque rect, so we can:
    // (1) skip clearing pixels covered by an opaque fill (per-row or full-band),
    // (2) skip shadow blending on pixels overwritten by a later opaque card,
    // (3) shade non-overlapping glyph runs over a clean opaque card via `GlyphLut`.
    let mut occs_buf = [std::mem::MaybeUninit::<BandOcc>::uninit(); 4];
    let mut n_occs = 0usize;
    let mut best_clear_occ: Option<(usize, usize, usize, usize)> = None;
    let mut best_clear_area = 0usize;
    let mut has_shadow_or_glyph = false;
    let mut band_item_ids_buf = [std::mem::MaybeUninit::<usize>::uninit(); 32];
    let mut n_band_items = 0usize;
    if has_occluder {
        for (pos, idx) in indices.clone().enumerate() {
            if n_band_items < band_item_ids_buf.len() {
                band_item_ids_buf[n_band_items].write(idx);
                n_band_items += 1;
            }
            let item = &items[idx];
            if matches!(item, Item::Shadow { .. } | Item::GlyphRun { .. }) {
                has_shadow_or_glyph = true;
            }
            if let Some((oy0, oy1, ox0, ox1, bg_color)) = opaque_inner_rect(item, w, y0, bh) {
                let area = (oy1 - oy0) * (ox1 - ox0);
                if area > best_clear_area {
                    best_clear_area = area;
                    best_clear_occ = Some((oy0, oy1, ox0, ox1));
                }
                if n_occs < occs_buf.len() {
                    occs_buf[n_occs].write((pos, oy0, oy1, ox0, ox1, bg_color));
                    n_occs += 1;
                }
            }
        }
    }
    // SAFETY: `occs_buf[..n_occs]` and `band_item_ids_buf[..n_band_items]` were initialized above.
    let occs = unsafe { std::slice::from_raw_parts(occs_buf.as_ptr().cast::<BandOcc>(), n_occs) };
    // SAFETY: `band_item_ids_buf[..n_band_items]` was initialized above.
    let band_item_ids = unsafe {
        std::slice::from_raw_parts(band_item_ids_buf.as_ptr().cast::<usize>(), n_band_items)
    };
    // Only split per-row band clears around an opaque occluder when it saves
    // at least 25% of the band; narrow bars (e.g. chart columns) are faster to
    // clear with a single contiguous band fill.
    if let Some((oy0, oy1, ox0, ox1)) = best_clear_occ
        && best_clear_area * 4 >= bh * w
    {
        let (cl0, cl1) = clear_x;
        if cl0 < cl1 && clear_rows != 0 {
            let a0 = (cl0 & !7).min(w);
            let a1 = cl1.next_multiple_of(8).min(w);
            let l_end = a1.min(ox0);
            let r_start = a0.max(ox1);
            let mut mask = u32::from(clear_rows) & ((1u32 << bh) - 1);
            while mask != 0 {
                let row_i = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let base = row_i * w;
                if row_i >= oy0 && row_i < oy1 {
                    if a0 < l_end {
                        fill_f16_span(&mut out_slice[base + a0..base + l_end], empty_f16);
                    }
                    if r_start < a1 {
                        fill_f16_span(&mut out_slice[base + r_start..base + a1], empty_f16);
                    }
                } else if a0 < a1 {
                    fill_f16_span(&mut out_slice[base + a0..base + a1], empty_f16);
                }
            }
        }
    } else {
        clear_band_x(
            out_slice, w, empty_f16, clear_x.0, clear_x.1, clear_rows, true,
        );
    }
    let acc = &mut scratch.coverage;
    let buffers = &mut scratch.buffers;
    let band_h_limit = y0 + bh;
    cherenkov_simd::dispatch!(level, simd => {
        const INV_255: f32 = 1.0 / 255.0;
        let space = cherenkov::BlendSpace::Linear;
        for (pos, idx) in indices.enumerate() {
            match &items[idx] {
                Item::Glyph {
                    mask: mask_ref,
                    x: ox,
                    y: oy,
                    paint: PaintData::Solid(color),
                    clip,
                } => {
                    let Some(mask) = mask_ref.get() else {
                        continue;
                    };
                    let (mut cx0, mut cx1, mut cy0, mut cy1) = (0usize, w, 0usize, bh);
                    if let Some(ClipMask::Rect(rect)) = clip.as_deref() {
                        cx0 = cx0.max(rect.x0.max(0) as usize);
                        cx1 = cx1.min(rect.x1.max(0) as usize);
                        cy0 = cy0.max((rect.y0.max(0) as usize).saturating_sub(y0));
                        cy1 = cy1.min((rect.y1.max(0) as usize).saturating_sub(y0));
                    }
                    if cx0 >= cx1 || cy0 >= cy1 {
                        continue;
                    }
                    let stored = *color;
                    let stored_vec = f32x4::load_array(simd, stored);
                    let stored_f16 = <[half::f16; 4] as PixelTarget>::pack_stored(stored);
                    let stored_unit = simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                    let stored_unit_arr = stored_unit.to_array();
                    let sa_unit = stored[3] * INV_255;
                    let opaque = stored[3] == 1.0;
                    blend_glyph_mask_f16(
                        simd,
                        mask,
                        *ox,
                        *oy,
                        out_slice,
                        w,
                        y0,
                        (cx0, cx1, cy0, cy1),
                        stored_f16,
                        &stored_unit_arr,
                        stored_unit,
                        sa_unit,
                        opaque,
                    );
                }
                Item::GlyphRun {
                    glyphs,
                    masks,
                    bbox,
                    paint: PaintData::Solid(color),
                    clip,
                } => {
                    let (mut cx0, mut cx1, mut cy0, mut cy1) = (0usize, w, 0usize, bh);
                    if let Some(ClipMask::Rect(rect)) = clip.as_deref() {
                        cx0 = cx0.max(rect.x0.max(0) as usize);
                        cx1 = cx1.min(rect.x1.max(0) as usize);
                        cy0 = cy0.max((rect.y0.max(0) as usize).saturating_sub(y0));
                        cy1 = cy1.min((rect.y1.max(0) as usize).saturating_sub(y0));
                    }
                    if cx0 >= cx1 || cy0 >= cy1 {
                        continue;
                    }
                    let gx0 = usize::from(bbox.x0).max(cx0).min(cx1);
                    let gx1 = usize::from(bbox.x1).max(gx0).min(cx1);
                    let gy0 = usize::from(bbox.y0).saturating_sub(y0).max(cy0).min(cy1);
                    let gy1 = usize::from(bbox.y1).saturating_sub(y0).max(gy0).min(cy1);
                    if gx0 >= gx1 || gy0 >= gy1 {
                        continue;
                    }
                    // If this glyph run sits cleanly inside a preceding opaque solid
                    // Rect/RoundedRect with no intervening item overlapping its bbox,
                    // shade non-overlapping glyphs via `GlyphLut` without framebuffer reads.
                    let clean_bg = if has_shadow_or_glyph && pos < n_band_items {
                        occs[..n_occs]
                            .iter()
                            .rev()
                            .find(|&&(opos, oy0, oy1, ox0, ox1, _)| {
                                opos < pos && oy0 <= gy0 && oy1 >= gy1 && ox0 <= gx0 && ox1 >= gx1
                            })
                            .and_then(|&(opos, _, _, _, _, bg_f16)| {
                                let abs_y0 = y0 + gy0;
                                let abs_y1 = y0 + gy1;
                                let clear = (opos + 1..pos).all(|k| {
                                    let (ix0, ix1, iy0, iy1) =
                                        direct_item_bounds(&items[band_item_ids[k]], w, band_h_limit);
                                    ix1 <= gx0 || gx1 <= ix0 || iy1 <= abs_y0 || abs_y1 <= iy0
                                });
                                clear.then_some(bg_f16)
                            })
                    } else {
                        None
                    };
                    let y_start = y0 + cy0;
                    let y_end = y0 + cy1;
                    if let Some(bg_color) = clean_bg {
                        let bg_f16 = <[half::f16; 4] as PixelTarget>::pack_stored(bg_color);
                        let lut = GlyphLut::get_or_build(&mut buffers.glyph_lut, *color, bg_f16);
                        let mut min_x0 = i64::MAX;
                        let mut max_x1 = i64::MIN;
                        let mut fallback = None;
                        for g in glyphs.iter() {
                            if usize::from(g.y1) <= y_start || usize::from(g.y0) >= y_end {
                                continue;
                            }
                            let mask = masks.get(g.slot);
                            let mx0 = i64::from(g.x) + i64::from(mask.left);
                            let mx1 = mx0 + i64::from(mask.w);
                            if mx0 >= max_x1 || mx1 <= min_x0 {
                                blend_glyph_mask_f16_lut(
                                    mask,
                                    g.x,
                                    g.y,
                                    out_slice,
                                    w,
                                    y0,
                                    (cx0, cx1, cy0, cy1),
                                    lut,
                                );
                            } else {
                                let &mut (
                                    stored_f16,
                                    ref stored_unit_arr,
                                    stored_unit,
                                    sa_unit,
                                    opaque,
                                ) = fallback.get_or_insert_with(|| {
                                    let stored = *color;
                                    let stored_vec = f32x4::load_array(simd, stored);
                                    let stored_f16 =
                                        <[half::f16; 4] as PixelTarget>::pack_stored(stored);
                                    let stored_unit =
                                        simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                                    let stored_unit_arr = stored_unit.to_array();
                                    let sa_unit = stored[3] * INV_255;
                                    let opaque = stored[3] == 1.0;
                                    (stored_f16, stored_unit_arr, stored_unit, sa_unit, opaque)
                                });
                                blend_glyph_mask_f16(
                                    simd,
                                    mask,
                                    g.x,
                                    g.y,
                                    out_slice,
                                    w,
                                    y0,
                                    (cx0, cx1, cy0, cy1),
                                    stored_f16,
                                    stored_unit_arr,
                                    stored_unit,
                                    sa_unit,
                                    opaque,
                                );
                            }
                            min_x0 = min_x0.min(mx0);
                            max_x1 = max_x1.max(mx1);
                        }
                    } else {
                        let stored = *color;
                        let stored_vec = f32x4::load_array(simd, stored);
                        let stored_f16 = <[half::f16; 4] as PixelTarget>::pack_stored(stored);
                        let stored_unit = simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                        let stored_unit_arr = stored_unit.to_array();
                        let sa_unit = stored[3] * INV_255;
                        let opaque = stored[3] == 1.0;
                        for g in glyphs.iter() {
                            if usize::from(g.y1) <= y_start || usize::from(g.y0) >= y_end {
                                continue;
                            }
                            let mask = masks.get(g.slot);
                            blend_glyph_mask_f16(
                                simd,
                                mask,
                                g.x,
                                g.y,
                                out_slice,
                                w,
                                y0,
                                (cx0, cx1, cy0, cy1),
                                stored_f16,
                                &stored_unit_arr,
                                stored_unit,
                                sa_unit,
                                opaque,
                            );
                        }
                    }
                }
                Item::Rect {
                    rect,
                    paint: PaintData::Solid(color),
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_rect_solid(simd, out_slice, w, y0, *rect, *color, space, clip_rect);
                }
                Item::Ellipse {
                    ellipse,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_ellipse_solid(
                        simd, out_slice, w, y0, *ellipse, *bbox, *color, space, clip_rect,
                    );
                }
                Item::RoundedRect {
                    rect,
                    radii,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_rounded_rect_solid(
                        simd, out_slice, w, y0, *rect, *radii, *bbox, *color, space, clip_rect,
                    );
                }
                Item::Shadow {
                    rbox,
                    radii,
                    sigma_eff,
                    color,
                    bbox,
                    clip,
                } => {
                    let clip_cov = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(ClipCoverage::Rect(*r)),
                        _ => None,
                    };
                    let sy0 = usize::try_from(bbox.y0)
                        .unwrap_or(0)
                        .saturating_sub(y0)
                        .min(bh);
                    let sy1 = usize::try_from(bbox.y1)
                        .unwrap_or(0)
                        .saturating_sub(y0)
                        .min(bh);
                    let sx0 = usize::try_from(bbox.x0).unwrap_or(0).min(w);
                    let sx1 = usize::try_from(bbox.x1).unwrap_or(0).min(w);
                    let occluder = occs[..n_occs]
                        .iter()
                        .find(|&&(opos, oy0, oy1, ox0, ox1, _)| {
                            opos > pos && oy0 < sy1 && oy1 > sy0 && ox0 < sx1 && ox1 > sx0
                        })
                        .map(|&(_, oy0, oy1, ox0, ox1, _)| (oy0, oy1, ox0, ox1));
                    shade_shadow_rows(
                        simd,
                        out_slice,
                        w,
                        y0,
                        rbox,
                        radii,
                        *sigma_eff,
                        color,
                        space,
                        *bbox,
                        clip_cov,
                        occluder,
                        (pos == 0).then_some(empty_color),
                    );
                }
                Item::Capsule {
                    ends,
                    geom,
                    radius,
                    round_caps,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_capsule_solid(
                        simd,
                        out_slice,
                        w,
                        y0,
                        *ends,
                        *geom,
                        *radius,
                        *round_caps,
                        *bbox,
                        *color,
                        space,
                        clip_rect,
                    );
                }
                Item::ConvexPoly {
                    verts,
                    count,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_convex_poly_solid(
                        simd, out_slice, w, y0, verts, *count, *bbox, *color, space, clip_rect,
                    );
                }
                Item::Polyline {
                    verts,
                    radius,
                    flags,
                    miter_8_8,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    let count = (*flags & 0xF) as u8;
                    let caps = [((*flags >> 4) & 3) as u8, ((*flags >> 6) & 3) as u8];
                    let join = ((*flags >> 8) & 3) as u8;
                    let miter_limit = f32::from(*miter_8_8) * (1.0 / 256.0);
                    shade_polyline_solid(
                        simd,
                        out_slice,
                        w,
                        y0,
                        verts,
                        count,
                        *radius,
                        caps,
                        join,
                        miter_limit,
                        *bbox,
                        *color,
                        space,
                        clip_rect,
                    );
                }
                Item::LongPolyline {
                    data,
                    offset,
                    bbox,
                    color,
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_long_polyline_solid(
                        simd, out_slice, w, y0, buffers, data, *offset, *bbox, *color, space,
                        clip_rect,
                    );
                }
                Item::Draw {
                    edges,
                    offset,
                    bbox,
                    paint: PaintData::Solid(color),
                    clip,
                } => {
                    let clip_rect = match clip.as_deref() {
                        Some(ClipMask::Rect(r)) => Some(*r),
                        _ => None,
                    };
                    shade_draw_solid(
                        simd,
                        acc,
                        out_slice,
                        w,
                        y0,
                        (edges, *offset),
                        *bbox,
                        *color,
                        space,
                        clip_rect,
                    );
                }
                _ => {}
            }
        }
    });
}

/// Rasterizes into `out`, converting each finished band to `f16`. Shading
/// runs at full `f32`; the store rounds once, at the output boundary.
#[expect(
    clippy::cast_possible_truncation,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "surface widths fit u16 (MAX_SURFACE <= 16384); band context and sparse-X f16 fast path travel together"
)]
pub fn render_bands_f16(
    pool: &rayon::ThreadPool,
    dispatch: &std::sync::Arc<BandDispatch>,
    scratches: &mut Vec<Scratch>,
    level: fearless_simd::Level,
    items: &[Item],
    index: &mut FrameIndex,
    clear: ([f32; 4], cherenkov::BlendSpace),
    out: &mut [[half::f16; 4]],
    w: usize,
    h: usize,
    peak: Option<&std::sync::atomic::AtomicU64>,
    has_backdrop: bool,
    meter: &mut FrameMeter,
    selected: Option<&cherenkov::damage::Region>,
    mut dirty_x: Option<&mut super::damage::BandDirtyX>,
) -> Result<(u32, u32), cherenkov::RenderError> {
    index.rebuild(items, w, h);
    meter.record_index(index.heap_bytes());
    let meter = &*meter;
    let index = &*index;
    let stats = stats(items);
    let background = Background::new(level, items, clear, has_backdrop);
    let empty_color = if background.space == cherenkov::BlendSpace::Linear {
        background.color
    } else {
        let mut px = [background.color];
        cherenkov_simd::dispatch!(level, simd => convert_span(
            simd, &mut px, background.space, cherenkov::BlendSpace::Linear));
        px[0]
    };
    let mut empty_f16 = [[half::f16::ZERO; 4]];
    store_f16(&mut empty_f16, &[empty_color]);
    let empty_f16 = empty_f16[0];
    let bg_bits = empty_f16.map(half::f16::to_bits);
    let linear_bg = background.space == cherenkov::BlendSpace::Linear;
    let n_bands = h.div_ceil(BAND_H);
    // Take `bg` before rasterization so a mid-frame error leaves clean-margin
    // metadata invalidated until a full repaint commits.
    let prev_bg = dirty_x.as_mut().and_then(|d| d.bg.take());
    let retained_ranges: Option<&[(u16, u16, u16)]> =
        if !has_backdrop && linear_bg && prev_bg == Some(bg_bits) {
            dirty_x
                .as_deref()
                .filter(|d| d.ranges.len() == n_bands)
                .map(|d| d.ranges.as_slice())
        } else {
            None
        };
    let clear_range = |b: usize, cur: (usize, usize), cur_rows: u16| -> (usize, usize, u16) {
        let Some(prev) = retained_ranges else {
            return (0, w, u16::MAX);
        };
        let (px0, px1, prows) = (
            usize::from(prev[b].0).min(w),
            usize::from(prev[b].1).min(w),
            prev[b].2,
        );
        let prev_non_empty = px0 < px1 && prows != 0;
        let cur_non_empty = cur.0 < cur.1 && cur_rows != 0;
        match (prev_non_empty, cur_non_empty) {
            (false, false) => (0, 0, 0),
            (true, false) => (px0, px1, prows),
            (false, true) => (cur.0, cur.1, cur_rows),
            (true, true) => (px0.min(cur.0), px1.max(cur.1), prows | cur_rows),
        }
    };
    let (effective_work, effective_bytes) = if retained_ranges.is_some()
        && let Some(raw_work) = index.frame_work()
    {
        let mut active_px = 0usize;
        let mut work = 0usize;
        let mut clear_px = 0usize;
        let mut visit_band = |b: usize| {
            let bh_b = (h - b * BAND_H).min(BAND_H);
            let is_empty = index.band_is_empty(b, items);
            let (cur_x, cur_rows) = if is_empty {
                ((0, 0), 0u16)
            } else {
                (index.band_x_bounds(b, w), index.band_row_mask(b))
            };
            let (cl0, cl1, cl_rows) = clear_range(b, cur_x, cur_rows);
            let active_rows = (u32::from(cl_rows) & ((1u32 << bh_b) - 1)).count_ones() as usize;
            let clear_w = if cl0 >= cl1 || active_rows == 0 {
                0
            } else {
                let a0 = (cl0 & !7).min(w);
                let a1 = cl1.next_multiple_of(8).min(w);
                if a1 - a0 > (w * 7) / 8 { w } else { a1 - a0 }
            };
            active_px += clear_w * active_rows;
            if is_empty || index.band_is_glyph_only(b) {
                clear_px += clear_w * active_rows;
                if !is_empty {
                    work += index.band_work(b).saturating_sub(1);
                }
            } else {
                work += index.band_work(b);
            }
        };
        if let Some(region) = selected {
            for rect in region.rectangles() {
                let b0 = (rect.y0() as usize).min(n_bands);
                let b1 = (rect.y1() as usize).min(n_bands);
                for b in b0..b1 {
                    visit_band(b);
                }
            }
        } else {
            for b in 0..n_bands {
                visit_band(b);
            }
        }
        let clear_bands = clear_px.div_ceil((w * BAND_H).max(1));
        (
            Some((work + clear_bands).min(raw_work)),
            Some(active_px * size_of::<[half::f16; 4]>()),
        )
    } else {
        (index.frame_work(), None)
    };
    for_each_band(
        pool,
        dispatch,
        scratches,
        out,
        w,
        h,
        index.coverage_capacity(has_backdrop),
        effective_work,
        effective_bytes,
        meter,
        selected,
        |y0, out_slice, scratch| {
            let b = y0 / BAND_H;
            if !has_backdrop && index.band_is_empty(b, items) {
                let (cl0, cl1, cl_rows) = clear_range(b, (0, 0), 0);
                clear_band_x(out_slice, w, empty_f16, cl0, cl1, cl_rows, false);
                return Ok(());
            }
            if !has_backdrop && linear_bg {
                if index.band_is_direct_f16(b) {
                    let cur_x = index.band_x_bounds(b, w);
                    let cur_rows = index.band_row_mask(b);
                    let (cl0, cl1, cl_rows) = clear_range(b, cur_x, cur_rows);
                    if !index.band_is_glyph_only(b)
                        || !try_shade_disjoint_glyphs_f16(
                            level,
                            items,
                            index.items(b, items),
                            out_slice,
                            w,
                            y0,
                            empty_f16,
                            (cl0, cl1),
                            cl_rows,
                            scratch,
                        )
                    {
                        shade_direct_f16(
                            level,
                            items,
                            index.items(b, items),
                            out_slice,
                            w,
                            y0,
                            empty_color,
                            empty_f16,
                            (cl0, cl1),
                            cl_rows,
                            index.band_has_occluder(b),
                            scratch,
                        );
                    }
                    return Ok(());
                }
                let (bx0, bx1) = index.band_x_bounds(b, w);
                if bx0 >= bx1 {
                    let (cl0, cl1, cl_rows) = clear_range(b, (0, 0), 0);
                    clear_band_x(out_slice, w, empty_f16, cl0, cl1, cl_rows, false);
                    return Ok(());
                }
                let ax0 = bx0 & !7;
                let ax1 = bx1.next_multiple_of(8).min(w);
                if ax1 - ax0 <= (w * 3) / 4 {
                    let (cl0, cl1, _) = clear_range(b, (ax0, ax1), u16::MAX);
                    let left_cl0 = (cl0 & !7).min(ax0);
                    let right_cl1 = cl1.next_multiple_of(8).min(w).max(ax1);
                    let bh = out_slice.len() / w;
                    let mut band_px = scratch.buffers.take_color_dirty(out_slice.len());
                    for r in 0..bh {
                        let row = r * w;
                        fill_solid_band(
                            level,
                            &mut band_px[row + ax0..row + ax1],
                            background.color,
                        );
                    }
                    let result = shade(
                        level,
                        items,
                        index,
                        background,
                        &mut band_px,
                        w,
                        y0,
                        h,
                        scratch,
                        peak,
                        false,
                        Some(meter),
                        true,
                    );
                    if result.is_ok() {
                        for r in 0..bh {
                            let row = r * w;
                            if left_cl0 < ax0 {
                                fill_f16_band(&mut out_slice[row + left_cl0..row + ax0], empty_f16);
                            }
                            store_f16(
                                &mut out_slice[row + ax0..row + ax1],
                                &band_px[row + ax0..row + ax1],
                            );
                            if ax1 < right_cl1 {
                                fill_f16_band(
                                    &mut out_slice[row + ax1..row + right_cl1],
                                    empty_f16,
                                );
                            }
                        }
                    }
                    scratch.buffers.give_color(band_px);
                    return result;
                }
            }
            let mut band_px = scratch.buffers.take_color_dirty(out_slice.len());
            let result = shade(
                level,
                items,
                index,
                background,
                &mut band_px,
                w,
                y0,
                h,
                scratch,
                peak,
                has_backdrop,
                Some(meter),
                false,
            );
            if result.is_ok() {
                store_f16(out_slice, &band_px);
            }
            scratch.buffers.give_color(band_px);
            result
        },
    )?;
    let had_retained = retained_ranges.is_some();
    if let Some(dx) = dirty_x
        && !has_backdrop
        && linear_bg
        && (had_retained || selected.is_none_or(cherenkov::damage::Region::is_full))
    {
        let band_range_u16 = |b: usize| -> (u16, u16, u16) {
            if index.band_is_empty(b, items) {
                (0, 0, 0)
            } else {
                let (x0, x1) = index.band_x_bounds(b, w);
                let rmask = if index.band_is_direct_f16(b) {
                    index.band_row_mask(b)
                } else {
                    u16::MAX
                };
                (
                    x0.min(usize::from(u16::MAX)) as u16,
                    x1.min(usize::from(u16::MAX)) as u16,
                    rmask,
                )
            }
        };
        if !had_retained || selected.is_none_or(cherenkov::damage::Region::is_full) {
            dx.ranges.resize(n_bands, (0, 0, 0));
            for (b, slot) in dx.ranges.iter_mut().enumerate() {
                *slot = band_range_u16(b);
            }
        } else if let Some(region) = selected {
            for rect in region.rectangles() {
                let b0 = (rect.y0() as usize).min(n_bands);
                let b1 = (rect.y1() as usize).min(n_bands);
                for (off, slot) in dx.ranges[b0..b1].iter_mut().enumerate() {
                    *slot = band_range_u16(b0 + off);
                }
            }
        }
        dx.bg = Some(bg_bits);
    }
    Ok(stats)
}

/// Rasterizes band by band in row order, delivering each finished band to
/// `sink` in the target's format. No full-frame buffer exists.
///
/// `emit` is the surface's conversion buffer for `LinearF16` output.
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
pub fn render_bands_stream(
    scratches: &mut Vec<Scratch>,
    level: fearless_simd::Level,
    items: &[Item],
    clear: ([f32; 4], cherenkov::BlendSpace),
    size: (usize, usize),
    emit: &mut Vec<[half::f16; 4]>,
    format: OffscreenFormat,
    sink: &mut dyn FnMut(BandOut<'_>),
    peak: Option<&std::sync::atomic::AtomicU64>,
    has_backdrop: bool,
    index: &FrameIndex,
    meter: &mut FrameMeter,
) -> Result<(u32, u32), cherenkov::RenderError> {
    let stats = stats(items);
    let background = Background::new(level, items, clear, has_backdrop);
    let (w, h) = size;
    meter.record_index(index.heap_bytes());
    let meter = &*meter;
    if scratches.is_empty() {
        scratches.push(Scratch::new());
    }
    let scratch = &mut scratches[0];
    scratch.prepare(w, index.coverage_capacity(has_backdrop));
    let band_len = w * h.min(BAND_H);
    let mut band_px = scratch.buffers.take_color_dirty(band_len);
    let mut y0 = 0;
    while y0 < h {
        let bh = (h - y0).min(BAND_H);
        if let Err(error) = shade(
            level,
            items,
            index,
            background,
            &mut band_px[..w * bh],
            w,
            y0,
            h,
            scratch,
            peak,
            has_backdrop,
            Some(meter),
            false,
        ) {
            scratch.buffers.give_color(band_px);
            scratch.finish_pass(Some(meter), band_len);
            return Err(error);
        }
        let y = u32::try_from(y0).unwrap_or(u32::MAX);
        match format {
            OffscreenFormat::LinearF32 => sink(BandOut {
                y,
                pixels: BandPixels::F32(&band_px[..w * bh]),
            }),
            OffscreenFormat::LinearF16 => {
                if emit.len() < w * bh {
                    emit.resize(w * bh, [half::f16::ZERO; 4]);
                } else {
                    emit.truncate(w * bh);
                }
                store_f16(emit, &band_px[..w * bh]);
                sink(BandOut {
                    y,
                    pixels: BandPixels::F16(emit.as_slice()),
                });
            }
        }
        y0 += bh;
    }
    scratch.buffers.give_color(band_px);
    scratch.finish_pass(Some(meter), band_len);
    debug_assert_eq!(
        meter.query_live.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    Ok(stats)
}

/// Fills an `f16` output band buffer directly with a constant pixel colour.
/// On non-Apple `aarch64`, uses non-temporal 64-byte stores (`stnp`) to avoid
/// read-for-ownership DRAM traffic when the frame exceeds the last-level cache;
/// on Apple Silicon, uses cached `stp` to stay resident in the SLC.
fn fill_f16_band(dst: &mut [[half::f16; 4]], color: [half::f16; 4]) {
    #[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
    {
        let blocks16 = dst.len() / 16;
        if blocks16 > 0 {
            let dst_ptr = dst.as_mut_ptr();
            // SAFETY: `dst` holds at least `blocks16 * 16` `[f16; 4]` pixels (`blocks16 * 128` bytes).
            // `ld1r` and `stnp` are mandatory ARMv8.0-A NEON instructions.
            unsafe {
                std::arch::asm!(
                    "ld1r {{v0.2d}}, [{col}]",
                    "2:",
                    "stnp q0, q0, [{dst}]",
                    "stnp q0, q0, [{dst}, #32]",
                    "stnp q0, q0, [{dst}, #64]",
                    "stnp q0, q0, [{dst}, #96]",
                    "add {dst}, {dst}, #128",
                    "subs {n}, {n}, #1",
                    "b.ne 2b",
                    col = in(reg) color.as_ptr(),
                    dst = inout(reg) dst_ptr => _,
                    n = inout(reg) blocks16 => _,
                    out("v0") _,
                    options(nostack),
                );
            }
        }
        let mut rem = &mut dst[blocks16 * 16..];
        if rem.len() >= 8 {
            let dst_ptr = rem.as_mut_ptr();
            // SAFETY: `rem` holds at least 8 `[f16; 4]` pixels (64 bytes).
            unsafe {
                std::arch::asm!(
                    "ld1r {{v0.2d}}, [{col}]",
                    "stnp q0, q0, [{dst}]",
                    "stnp q0, q0, [{dst}, #32]",
                    col = in(reg) color.as_ptr(),
                    dst = in(reg) dst_ptr,
                    out("v0") _,
                    options(nostack),
                );
            }
            rem = &mut rem[8..];
        }
        for pixel in rem {
            *pixel = color;
        }
    }
    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    {
        fill_f16_span(dst, color);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        fill_f16_span(dst, color);
    }
}

/// Fills an `f16` shape span with cached NEON stores (`stp`), keeping the
/// written pixels hot in L1/L2 for subsequent overlapping primitives.
#[inline]
fn fill_f16_span(dst: &mut [[half::f16; 4]], color: [half::f16; 4]) {
    #[cfg(target_arch = "aarch64")]
    {
        let mut len = dst.len();
        if len >= 4 {
            let mut dst_ptr = dst.as_mut_ptr();
            let blocks16 = len >> 4;
            if blocks16 > 0 {
                // SAFETY: `dst` holds at least `blocks16 * 16` `[f16; 4]` pixels (`blocks16 * 128` bytes).
                // `ld1r` and `stp` are mandatory ARMv8.0-A NEON instructions.
                unsafe {
                    std::arch::asm!(
                        "ld1r {{v0.2d}}, [{col}]",
                        "2:",
                        "stp q0, q0, [{dst}]",
                        "stp q0, q0, [{dst}, #32]",
                        "stp q0, q0, [{dst}, #64]",
                        "stp q0, q0, [{dst}, #96]",
                        "add {dst}, {dst}, #128",
                        "subs {n}, {n}, #1",
                        "b.ne 2b",
                        col = in(reg) color.as_ptr(),
                        dst = inout(reg) dst_ptr,
                        n = inout(reg) blocks16 => _,
                        out("v0") _,
                        options(nostack),
                    );
                }
                len &= 15;
            }
            let quads = len >> 2;
            if quads > 0 {
                // SAFETY: `dst_ptr` points to at least `quads * 4` `[f16; 4]` pixels (`quads * 32` bytes).
                unsafe {
                    std::arch::asm!(
                        "ld1r {{v0.2d}}, [{col}]",
                        "2:",
                        "stp q0, q0, [{dst}], #32",
                        "subs {n}, {n}, #1",
                        "b.ne 2b",
                        col = in(reg) color.as_ptr(),
                        dst = inout(reg) dst_ptr,
                        n = inout(reg) quads => _,
                        out("v0") _,
                        options(nostack),
                    );
                }
                len &= 3;
            }
            for i in 0..len {
                // SAFETY: `i < len` stays within `dst`.
                unsafe {
                    dst_ptr.add(i).write(color);
                }
            }
            return;
        }
        for pixel in dst {
            *pixel = color;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let (groups, tail) = dst.as_chunks_mut::<4>();
        for group in groups {
            group[0] = color;
            group[1] = color;
            group[2] = color;
            group[3] = color;
        }
        for pixel in tail {
            *pixel = color;
        }
    }
}

/// Converts `src` to `f16` over `dst` with wide SIMD stores: on `aarch64`,
/// unrolls 8 pixels per 64-byte cache line with baseline ARMv8.0-A NEON
/// `fcvtn` + `fcvtn2` and `ldp`/`stp` (or `stnp` on non-Apple `aarch64` to
/// eliminate DRAM RFO reads); on other targets, delegates to `half`.
fn store_f16(dst: &mut [[half::f16; 4]], src: &[[f32; 4]]) {
    assert_eq!(dst.len(), src.len(), "store_f16 slice length mismatch");
    #[cfg(target_arch = "aarch64")]
    {
        let blocks8 = dst.len() / 8;
        let off = if blocks8 > 0 {
            let src_ptr = src.as_ptr();
            let dst_ptr = dst.as_mut_ptr();
            #[cfg(target_vendor = "apple")]
            // SAFETY: `dst` and `src` are disjoint live slices with at least `blocks8 * 8`
            // elements (`blocks8 * 128` bytes of f32 and `blocks8 * 64` bytes of f16).
            // `ldp`, `fcvtn`, `fcvtn2`, and `stp` are mandatory ARMv8.0-A NEON instructions.
            unsafe {
                std::arch::asm!(
                    "2:",
                    "ldp q0, q1, [{src}], #32",
                    "ldp q2, q3, [{src}], #32",
                    "fcvtn  v0.4h, v0.4s",
                    "fcvtn2 v0.8h, v1.4s",
                    "fcvtn  v2.4h, v2.4s",
                    "fcvtn2 v2.8h, v3.4s",
                    "ldp q4, q5, [{src}], #32",
                    "ldp q6, q7, [{src}], #32",
                    "fcvtn  v4.4h, v4.4s",
                    "fcvtn2 v4.8h, v5.4s",
                    "fcvtn  v6.4h, v6.4s",
                    "fcvtn2 v6.8h, v7.4s",
                    "stp q0, q2, [{dst}], #32",
                    "stp q4, q6, [{dst}], #32",
                    "subs {n}, {n}, #1",
                    "b.ne 2b",
                    src = inout(reg) src_ptr => _,
                    dst = inout(reg) dst_ptr => _,
                    n = inout(reg) blocks8 => _,
                    out("v0") _,
                    out("v1") _,
                    out("v2") _,
                    out("v3") _,
                    out("v4") _,
                    out("v5") _,
                    out("v6") _,
                    out("v7") _,
                    options(nostack),
                );
            }
            #[cfg(not(target_vendor = "apple"))]
            // SAFETY: Same disjoint live-slice bounds as above; `stnp` is ARMv8.0-A NEON.
            unsafe {
                std::arch::asm!(
                    "2:",
                    "ldp q0, q1, [{src}], #32",
                    "ldp q2, q3, [{src}], #32",
                    "fcvtn  v0.4h, v0.4s",
                    "fcvtn2 v0.8h, v1.4s",
                    "fcvtn  v2.4h, v2.4s",
                    "fcvtn2 v2.8h, v3.4s",
                    "ldp q4, q5, [{src}], #32",
                    "ldp q6, q7, [{src}], #32",
                    "fcvtn  v4.4h, v4.4s",
                    "fcvtn2 v4.8h, v5.4s",
                    "fcvtn  v6.4h, v6.4s",
                    "fcvtn2 v6.8h, v7.4s",
                    "stnp q0, q2, [{dst}]",
                    "stnp q4, q6, [{dst}, #32]",
                    "add {dst}, {dst}, #64",
                    "subs {n}, {n}, #1",
                    "b.ne 2b",
                    src = inout(reg) src_ptr => _,
                    dst = inout(reg) dst_ptr => _,
                    n = inout(reg) blocks8 => _,
                    out("v0") _,
                    out("v1") _,
                    out("v2") _,
                    out("v3") _,
                    out("v4") _,
                    out("v5") _,
                    out("v6") _,
                    out("v7") _,
                    options(nostack),
                );
            }
            blocks8 * 8
        } else {
            0
        };
        if off < dst.len() {
            dst[off..]
                .as_flattened_mut()
                .convert_from_f32_slice(src[off..].as_flattened());
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        dst.as_flattened_mut()
            .convert_from_f32_slice(src.as_flattened());
    }
}

const fn slice_len(w: usize, bh: usize) -> usize {
    w * bh
}

/// `run` exactly once per dispatched CPU level: the band passes and
/// `run`'s own recursion enter through this boundary, so `run`'s
/// `#[inline(always)]` body exists once per level rather than once per
/// call site.
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
#[inline(never)]
fn run_at(
    level: fearless_simd::Level,
    items: &[Item],
    index: &FrameIndex,
    sel: Selection<'_>,
    limit: usize,
    band: &mut Band<'_>,
    acc: &mut Compiler,
    stack: &mut Vec<Plane>,
    buffers: &mut Buffers,
    ctx: &mut FrameCtx<'_>,
    depth: usize,
) -> Result<(), cherenkov::RenderError> {
    cherenkov_simd::dispatch!(level, simd => run(simd, items, index, sel, limit, band, acc, stack, buffers, ctx, depth))
}

#[expect(
    clippy::too_many_lines,
    reason = "keeps ordered item processing and recursive filter scopes together"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the band context travels together"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level so mul_add is one instruction"
    ),
    inline(always)
)]
fn run<S: Simd>(
    simd: S,
    items: &[Item],
    index: &FrameIndex,
    sel: Selection<'_>,
    limit: usize,
    band: &mut Band<'_>,
    acc: &mut Compiler,
    stack: &mut Vec<Plane>,
    buffers: &mut Buffers,
    ctx: &mut FrameCtx<'_>,
    depth: usize,
) -> Result<(), cherenkov::RenderError> {
    let bh = band.fb.len() / band.w;
    let mut clips = buffers.clips.pop().unwrap_or_default();
    let h = ctx.h;
    // Item indexes below `skip` were consumed by a filter scope's
    // nested run.
    let mut skip = 0usize;
    for i in sel {
        if i < skip {
            continue;
        }
        match &items[i] {
            Item::Draw {
                edges,
                offset,
                bbox,
                paint,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.draw(
                    simd,
                    acc,
                    stack,
                    (edges, *offset),
                    *bbox,
                    paint,
                    clip.as_ref(),
                );
            }
            Item::Rect { rect, paint, clip } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.rect(simd, stack, *rect, paint, clip.as_ref());
            }
            Item::Ellipse {
                ellipse,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.ellipse(simd, stack, *ellipse, *bbox, *color, clip.as_ref());
            }
            Item::RoundedRect {
                rect,
                radii,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.rounded_rect(simd, stack, *rect, *radii, *bbox, *color, clip.as_ref());
            }
            Item::Capsule {
                ends,
                geom,
                radius,
                round_caps,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.capsule(
                    simd,
                    stack,
                    *ends,
                    *geom,
                    *radius,
                    *round_caps,
                    *bbox,
                    *color,
                    clip.as_ref(),
                );
            }
            Item::ConvexPoly {
                verts,
                count,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.convex_poly(simd, stack, verts, *count, *bbox, *color, clip.as_ref());
            }
            Item::Polyline {
                verts,
                radius,
                flags,
                miter_8_8,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.polyline(
                    simd,
                    stack,
                    verts,
                    (*flags & 0xF) as u8,
                    *radius,
                    [((*flags >> 4) & 3) as u8, ((*flags >> 6) & 3) as u8],
                    ((*flags >> 8) & 3) as u8,
                    f32::from(*miter_8_8) * (1.0 / 256.0),
                    *bbox,
                    *color,
                    clip.as_ref(),
                );
            }
            Item::LongPolyline {
                data,
                offset,
                bbox,
                color,
                clip,
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.long_polyline(
                    simd,
                    stack,
                    buffers,
                    data,
                    *offset,
                    *bbox,
                    *color,
                    clip.as_ref(),
                );
            }
            Item::PushIsolate { space } => stack.push(Plane {
                buf: buffers.take_color(slice_len(band.w, bh)),
                space: *space,
            }),
            Item::PopIsolate {
                opacity,
                blend,
                clip,
            } => {
                let Some(plane) = stack.pop() else {
                    continue;
                };
                band.composite_isolate(
                    simd,
                    (&plane.buf, plane.space),
                    *opacity,
                    *blend,
                    clips.prepare(
                        clip.as_ref(),
                        band.y0..band.y0 + bh,
                        band.w,
                        acc,
                        ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                    ),
                    stack,
                );
                buffers.give_color(plane.buf);
            }
            Item::PushFilter { end, apron, space } => {
                let scope_end = usize::try_from(*end)
                    .map_err(|_| cherenkov::RenderError::Render("invalid filter scope".into()))?;
                if scope_end <= i || scope_end >= limit {
                    return Err(RenderError::Render("invalid filter scope".into()));
                }
                let Some(Item::PopFilter {
                    filter,
                    opacity,
                    blend,
                    clip,
                }) = items.get(scope_end)
                else {
                    return Err(RenderError::Render("invalid filter scope".into()));
                };
                let y1 = band.y0 + bh;
                let top = band.y0.saturating_sub(*apron);
                let bottom = y1.saturating_add(*apron).min(h);
                #[cfg(feature = "shaders")]
                let frozen = filter.0.frozen_capture();
                #[cfg(feature = "shaders")]
                let replayed =
                    if let Some(captured) = frozen.and_then(super::filter::FrozenCapture::get) {
                        let mut window = buffers.take_color_dirty(band.w * (bottom - top));
                        captured.copy_window(top, bottom, band.w, &mut window);
                        if let Err(error) = run_filter(filter, &mut window, top, (band.w, h)) {
                            buffers.give_color(window);
                            return Err(error);
                        }
                        if *space == cherenkov::BlendSpace::SrgbEncoded {
                            let first = (band.y0 - top) * band.w;
                            convert_span(
                                simd,
                                &mut window[first..first + band.fb.len()],
                                cherenkov::BlendSpace::Linear,
                                cherenkov::BlendSpace::SrgbEncoded,
                            );
                        }
                        Some(window)
                    } else {
                        None
                    };
                #[cfg(not(feature = "shaders"))]
                let replayed: Option<Vec<[f32; 4]>> = None;
                let window = if let Some(window) = replayed {
                    window
                } else {
                    let mut window = buffers.take_color(band.w * (bottom - top));
                    let coverage = buffers.take_coverage(
                        band.w,
                        index.coverage_capacity(true).unwrap_or(0),
                        bottom - top,
                    );
                    let mut nested = buffers.take_sel_items(depth, ctx.meter);
                    index.query_items(i + 1..scope_end, (top, bottom), &mut nested);
                    buffers.charge_sel_items(depth, &nested, ctx.meter);
                    let nested_result = {
                        let mut filter_band = Band {
                            fb: &mut window,
                            w: band.w,
                            y0: top,
                            space: *space,
                        };
                        let mut filter_acc = coverage;
                        let mut filter_stack = Vec::new();
                        let result = run_at(
                            ctx.level,
                            items,
                            index,
                            index.selected(&nested, items),
                            scope_end,
                            &mut filter_band,
                            &mut filter_acc,
                            &mut filter_stack,
                            buffers,
                            ctx,
                            depth + 1,
                        );
                        for plane in filter_stack {
                            buffers.give_color(plane.buf);
                        }
                        buffers.give_coverage(filter_acc);
                        result
                    };
                    buffers.give_sel_items(depth, nested);
                    if let Err(error) = nested_result {
                        buffers.give_color(window);
                        return Err(error);
                    }
                    if let Err(error) = apply_filter(
                        simd,
                        filter,
                        #[cfg(feature = "shaders")]
                        frozen,
                        &mut window,
                        *space,
                        top,
                        (band.w, h),
                    ) {
                        buffers.give_color(window);
                        return Err(error);
                    }
                    window
                };
                let first = (band.y0 - top) * band.w;
                let central = &window[first..first + band.fb.len()];
                band.composite_isolate(
                    simd,
                    (central, *space),
                    *opacity,
                    *blend,
                    clips.prepare(
                        clip.as_ref(),
                        band.y0..band.y0 + bh,
                        band.w,
                        acc,
                        ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                    ),
                    stack,
                );
                buffers.give_color(window);
                skip = scope_end + 1;
            }
            Item::PopFilter { .. } => {
                return Err(RenderError::Render("unpaired filter scope".into()));
            }
            #[cfg(feature = "shaders")]
            Item::PushContentEffect { end, apron, space } => {
                let scope_end = usize::try_from(*end)
                    .map_err(|_| RenderError::Render("invalid content-effect scope".into()))?;
                if scope_end <= i || scope_end >= limit {
                    return Err(RenderError::Render("invalid content-effect scope".into()));
                }
                let Some(Item::PopContentEffect {
                    effect,
                    opacity,
                    blend,
                    clip,
                }) = items.get(scope_end)
                else {
                    return Err(RenderError::Render("invalid content-effect scope".into()));
                };
                let y1 = band.y0 + bh;
                let top = band.y0.saturating_sub(*apron);
                let bottom = y1.saturating_add(*apron).min(h);
                let mut window = buffers.take_color(band.w * (bottom - top));
                let coverage = buffers.take_coverage(
                    band.w,
                    index.coverage_capacity(true).unwrap_or(0),
                    bottom - top,
                );
                let mut nested = buffers.take_sel_items(depth, ctx.meter);
                index.query_items(i + 1..scope_end, (top, bottom), &mut nested);
                buffers.charge_sel_items(depth, &nested, ctx.meter);
                let nested_result = {
                    let mut scope_band = Band {
                        fb: &mut window,
                        w: band.w,
                        y0: top,
                        space: *space,
                    };
                    let mut scope_acc = coverage;
                    let mut scope_stack = Vec::new();
                    let result = run_at(
                        ctx.level,
                        items,
                        index,
                        index.selected(&nested, items),
                        scope_end,
                        &mut scope_band,
                        &mut scope_acc,
                        &mut scope_stack,
                        buffers,
                        ctx,
                        depth + 1,
                    );
                    for plane in scope_stack {
                        buffers.give_color(plane.buf);
                    }
                    buffers.give_coverage(scope_acc);
                    result
                };
                buffers.give_sel_items(depth, nested);
                if let Err(error) = nested_result {
                    buffers.give_color(window);
                    return Err(error);
                }
                let mut shaded = buffers.take_color(band.w * bh);
                shade_content_effect(
                    effect,
                    &window,
                    (band.w, top, bottom),
                    *space,
                    &mut shaded,
                    (band.y0, bh),
                    blend.1,
                );
                buffers.give_color(window);
                band.composite_isolate(
                    simd,
                    (&shaded, blend.1),
                    *opacity,
                    *blend,
                    clips.prepare(
                        clip.as_ref(),
                        band.y0..band.y0 + bh,
                        band.w,
                        acc,
                        ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                    ),
                    stack,
                );
                buffers.give_color(shaded);
                skip = scope_end + 1;
            }
            #[cfg(feature = "shaders")]
            Item::PopContentEffect { .. } => {
                return Err(RenderError::Render("unpaired content-effect scope".into()));
            }
            Item::Capture(capture) => {
                let rows = match ctx.top.iter().find(|(j, _)| *j == i) {
                    Some((_, rows)) => *rows,
                    None => capture_rows(
                        ctx.level,
                        capture,
                        items,
                        ctx.surface,
                        (band.w, h),
                        ctx.meter,
                    ),
                };
                if let Some(rows) = rows {
                    capture_band(simd, band, stack.as_slice(), buffers, ctx, capture, rows)?;
                }
            }
            Item::Sample {
                group,
                bounds,
                clip,
                effect,
                union,
                space,
            } => {
                if let Some(capture) = ctx.captures.get(group) {
                    band.sample(
                        simd,
                        capture,
                        *bounds,
                        clips.prepare(
                            clip.as_ref(),
                            band.y0..band.y0 + bh,
                            band.w,
                            acc,
                            ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                        ),
                        effect,
                        union.as_ref(),
                        *space,
                        stack.as_mut_slice(),
                    );
                }
            }
            Item::Shadow {
                rbox,
                radii,
                sigma_eff,
                color,
                bbox,
                clip,
            } => band.shadow(
                simd,
                stack,
                rbox,
                radii,
                *sigma_eff,
                color,
                *bbox,
                clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                ),
            ),
            Item::Project(item) => {
                let clip = clips.prepare(
                    item.clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                band.project(simd, stack, item, clip);
            }
            Item::Silhouette { mask, paint, clip } => {
                band.silhouette(
                    simd,
                    stack,
                    mask,
                    paint,
                    clips
                        .prepare(
                            clip.as_ref(),
                            band.y0..band.y0 + bh,
                            band.w,
                            acc,
                            ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                        )
                        .as_ref(),
                );
            }
            Item::Glyph {
                mask,
                x,
                y,
                paint,
                clip,
            } => band.glyph(
                simd,
                stack,
                mask,
                *x,
                *y,
                paint,
                clips
                    .prepare(
                        clip.as_ref(),
                        band.y0..band.y0 + bh,
                        band.w,
                        acc,
                        ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                    )
                    .as_ref(),
            ),
            Item::GlyphRun {
                glyphs,
                masks,
                paint,
                clip,
                ..
            } => {
                let clip = clips.prepare(
                    clip.as_ref(),
                    band.y0..band.y0 + bh,
                    band.w,
                    acc,
                    ctx.meter.map(|m| (&mut buffers.clip_charge, m)),
                );
                let y_start = band.y0;
                let y_end = band.y0 + bh;
                for g in glyphs.iter() {
                    if usize::from(g.y1) <= y_start || usize::from(g.y0) >= y_end {
                        continue;
                    }
                    band.glyph_mask(
                        simd,
                        stack,
                        masks.get(g.slot),
                        g.x,
                        g.y,
                        paint,
                        clip.as_ref(),
                    );
                }
            }
        }
    }
    if !clips.cells.is_empty() {
        let before = buffers.clips.capacity();
        buffers.clips.push(clips);
        let bytes = ((buffers.clips.capacity() - before) * size_of::<ClipScratch>()) as u64;
        clip_alloc(bytes, ctx.meter);
        buffers.clip_charge += bytes;
    }
    Ok(())
}

/// Runs `filter` over `pixels` stored in `space`. A filter works in the
/// linear working space whatever space its scope stores: sRGB-encoded
/// pixels are decoded before it and encoded again after it.
fn apply_filter<S: Simd>(
    simd: S,
    filter: &FrameFilter,
    #[cfg(feature = "shaders")] frozen: Option<&super::filter::FrozenCapture>,
    pixels: &mut [[f32; 4]],
    space: cherenkov::BlendSpace,
    top: usize,
    size: (usize, usize),
) -> Result<(), cherenkov::RenderError> {
    let encoded = space == cherenkov::BlendSpace::SrgbEncoded;
    if encoded {
        convert_span(
            simd,
            pixels,
            cherenkov::BlendSpace::SrgbEncoded,
            cherenkov::BlendSpace::Linear,
        );
    }
    #[cfg(feature = "shaders")]
    if let Some(frozen) = frozen {
        let rows = pixels.len().checked_div(size.0).unwrap_or(0);
        frozen.record_rows(top, rows, size.0, pixels);
    }
    run_filter(filter, pixels, top, size)?;
    if encoded {
        convert_span(
            simd,
            pixels,
            cherenkov::BlendSpace::Linear,
            cherenkov::BlendSpace::SrgbEncoded,
        );
    }
    Ok(())
}

/// Runs `filter` over `pixels` as they are stored: the premultiplied
/// values it averages are those of the pixels' own space.
fn run_filter(
    (filter, params): &FrameFilter,
    pixels: &mut [[f32; 4]],
    top: usize,
    size: (usize, usize),
) -> Result<(), cherenkov::RenderError> {
    filter
        .apply(
            params,
            &WorkingSpace::LINEAR_DISPLAY_P3,
            &mut CpuImage { pixels, top, size },
        )
        .map_err(|error| match error {
            CpuFilterError::GpuImage { .. } => {
                cherenkov::RenderError::Unsupported(crate::names::FILTER_GPU_IMAGE)
            }
            other => cherenkov::RenderError::Render(format!("CPU filter failed: {other}")),
        })
}

/// Runs one backdrop group's capture for this band: copies the device
/// rows under the chain's window of the nearest semantic level with the
/// trailing `flatten` looked-through levels composited raw over it,
/// resolves them onto the capture grid when the capture is reduced,
/// applies the group's chain, and keeps the `rows.kept` texel rows for
/// this band's samples.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "device spans of texels inside the surface are small and non-negative"
)]
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(
    not(debug_assertions),
    expect(
        clippy::inline_always,
        reason = "compiled under the dispatched CPU level so mul_add is one instruction"
    ),
    inline(always)
)]
fn capture_band<S: Simd>(
    simd: S,
    band: &Band<'_>,
    stack: &[Plane],
    buffers: &mut Buffers,
    ctx: &mut FrameCtx<'_>,
    item: &CaptureItem,
    rows: CaptureRows,
) -> Result<(), cherenkov::RenderError> {
    let (kept0, kept1) = rows.kept;
    let (w, h) = (band.w, ctx.h);
    let region = item.region;
    let rx0 = usize::try_from(region.x0).unwrap_or(0);
    let rx1 = usize::try_from(region.x1).unwrap_or(0).min(w);
    let ry0 = usize::try_from(region.y0).unwrap_or(0);
    let ry1 = usize::try_from(region.y1).unwrap_or(0);
    let rw = rx1.saturating_sub(rx0);
    // The texel window the chain reads: `kept` plus `apron` rows, clamped
    // to the region.
    let win0 = kept0.saturating_sub(item.apron).max(ry0);
    let win1 = kept1.saturating_add(item.apron).min(ry1);
    let texel_rows = win1.saturating_sub(win0);
    if rw == 0 || texel_rows == 0 {
        return Ok(());
    }
    // The device rows and columns under the window's texels.
    let reduced = !item.scale.is_full();
    let s = f64::from(item.scale.get());
    let ((d0, d1), (c0, c1)) = if reduced {
        (
            (
                span(win0, s, h).0.floor() as usize,
                span(win1 - 1, s, h).1.ceil() as usize,
            ),
            (
                span(rx0, s, w).0.floor() as usize,
                span(rx1 - 1, s, w).1.ceil() as usize,
            ),
        )
    } else {
        ((win0, win1), (rx0, rx1))
    };
    let bh = band.fb.len() / w;
    if d0 < band.y0 || d1 > band.y0 + bh {
        return Err(cherenkov::RenderError::Render(
            "backdrop capture reads outside the run window".into(),
        ));
    }
    let cw = c1 - c0;
    let mut flat = buffers.take_color(cw * (d1 - d0));
    let stored = match flatten(band, stack, item.flatten, (d0, d1), (c0, c1), &mut flat) {
        Ok(space) => space,
        Err(error) => {
            buffers.give_color(flat);
            return Err(error);
        }
    };
    // The capture's area mean, chain and pyramid average premultiplied
    // values in the group's working space.
    let space = item.space;
    convert_span(simd, &mut flat, stored, space);
    let mut canvas = if reduced {
        let mut canvas = buffers.take_color(rw * texel_rows);
        let mut across = buffers.take_color(rw * (d1 - d0));
        resolve(
            Resolved {
                src: &flat,
                origin: (c0, d0),
                width: cw,
            },
            (&mut across, &mut canvas),
            (rx0, win0, rw),
            (w, h),
            s,
        );
        buffers.give_color(across);
        buffers.give_color(flat);
        canvas
    } else {
        flat
    };
    if let Some(filter) = &item.filter {
        run_filter(filter, &mut canvas, win0 - ry0, (rw, ry1 - ry0))?;
    }
    let kept_rows = kept1 - kept0;
    let mut buf = buffers.take_color_dirty(rw * kept_rows);
    buf.copy_from_slice(&canvas[(kept0 - win0) * rw..(kept0 - win0) * rw + rw * kept_rows]);
    // A levelled group's pyramid over the chain's output: `canvas` is
    // level 0, holding the `win0..win1` window.
    let levels = capture_pyramid(&canvas, item, &rows, (rw, ry0, ry1, win0), buffers);
    buffers.give_color(canvas);
    buffers.meter.captured = true;
    ctx.captures.insert(
        item.group,
        Capture {
            buf,
            scale: item.scale,
            y0: kept0,
            rows: kept_rows,
            x0: rx0,
            w: rw,
            ry0,
            #[cfg(feature = "shaders")]
            rh: ry1 - ry0,
            levels,
            device_rows: rows.device,
            device_cols: (c0, c1),
            space,
        },
    );
    Ok(())
}

/// Builds levels `1..item.levels` of a levelled capture: level `k` texel
/// `(x, y)` is the mean of level `k − 1` texels `(2x..=2x+1, 2y..=2y+1)`,
/// a partial box at the spec edge averaging the texels present — the
/// GPU reduce's exact 2×2 box. Each level's source is the previous
/// level's kept rows (`canvas` is level 0's, holding the `win0..win1`
/// texel window).
fn capture_pyramid(
    canvas: &[[f32; 4]],
    item: &CaptureItem,
    rows: &CaptureRows,
    (rw, ry0, ry1, win0): (usize, usize, usize, usize),
    buffers: &mut Buffers,
) -> Vec<CaptureLevel> {
    let mut levels: Vec<CaptureLevel> = Vec::new();
    if item.levels <= 1 {
        return levels;
    }
    // `sh`/`sw` are the source level's spec extent; `gy0` its grid
    // origin in absolute rows (`ry0 / 2^{k−1}`, exact since the region
    // is `2^{n−1}`-aligned); `src_y0` the first row its buf actually
    // holds.
    let (mut sw, mut sh, mut gy0, mut src_y0) = (rw, ry1 - ry0, ry0, win0);
    for (k, &range) in (1..item.levels as usize).zip(rows.levels.iter()) {
        let dw = sw.div_ceil(2);
        let (r0, r1) = range;
        let mut dst = buffers.take_color(r1.saturating_sub(r0) * dw);
        if r0 < r1 {
            let src: &[[f32; 4]] = levels
                .last()
                .map_or_else(|| canvas, |prev| prev.buf.as_slice());
            match item.pyramid {
                cherenkov::CapturePyramid::Box => {
                    reduce_rows(src, sw, (src_y0, gy0 + sh), (r0, r1), &mut dst);
                }
                cherenkov::CapturePyramid::Gaussian => {
                    reduce_rows_gaussian(src, sw, (src_y0, gy0, gy0 + sh), (r0, r1), &mut dst);
                }
            }
        }
        src_y0 = r0;
        gy0 >>= 1;
        sh = sh.div_ceil(2);
        sw = dw;
        levels.push(CaptureLevel {
            buf: dst,
            // The kept window relative to the level's grid origin
            // (`ry0 / 2^k`), which `capture_sample_at` subtracts.
            y0: r0 - (ry0 >> k),
            rows: r1.saturating_sub(r0),
            w: dw,
        });
    }
    levels
}

/// Rows `r0..r1` of the next pyramid level into `dst`, reduced from
/// `src`: the source level's rows from `src_y0` on, `sw` texels wide,
/// on a grid whose rows end at `src_end`. Texel `(x, r)` is the mean of
/// the source texels `(2x..=2x+1, 2r..=2r+1)` inside the grid — a
/// partial box at the right edge, the bottom edge or the corner averages
/// the texels present.
#[expect(
    clippy::cast_precision_loss,
    reason = "a partial 2×2 box holds at most 4 texels"
)]
fn reduce_rows(
    src: &[[f32; 4]],
    sw: usize,
    (src_y0, src_end): (usize, usize),
    (r0, r1): (usize, usize),
    dst: &mut [[f32; 4]],
) {
    let dw = sw.div_ceil(2);
    for r in r0..r1 {
        let (y0, y1) = (2 * r, (2 * r + 1).min(src_end - 1));
        for x in 0..dw {
            let (x0, x1) = (2 * x, (2 * x + 1).min(sw - 1));
            let mut acc = [0f32; 4];
            for row in y0..=y1 {
                for xx in x0..=x1 {
                    let c = src[(row - src_y0) * sw + xx];
                    acc[0] += c[0];
                    acc[1] += c[1];
                    acc[2] += c[2];
                    acc[3] += c[3];
                }
            }
            let n = ((y1 - y0 + 1) * (x1 - x0 + 1)) as f32;
            dst[(r - r0) * dw + x] = [acc[0] / n, acc[1] / n, acc[2] / n, acc[3] / n];
        }
    }
}

/// Rows `r0..r1` of the next Gaussian pyramid level into `dst`: texel
/// `(x, r)` is `Σ_{a, b ∈ 0..=5} w[a]·w[b]·src(2x − 2 + a, 2r − 2 + b)`
/// with `w = [1, 5, 10, 10, 5, 1] / 32`, row and column indices clamped to the
/// source level's grid — rows `grid_start..grid_end`, `sw` columns —
/// values unclamped. `src` holds the source rows from `src_y0` on.
fn reduce_rows_gaussian(
    src: &[[f32; 4]],
    sw: usize,
    (src_y0, grid_start, grid_end): (usize, usize, usize),
    (r0, r1): (usize, usize),
    dst: &mut [[f32; 4]],
) {
    const W: [f32; 6] = [0.03125, 0.15625, 0.3125, 0.3125, 0.15625, 0.03125];
    let dw = sw.div_ceil(2);
    for r in r0..r1 {
        for x in 0..dw {
            let mut acc = [0f32; 4];
            for (b, wy) in W.iter().enumerate() {
                let row = (2 * r + b)
                    .saturating_sub(2)
                    .clamp(grid_start, grid_end - 1);
                for (a, wx) in W.iter().enumerate() {
                    let col = (2 * x + a).saturating_sub(2).min(sw - 1);
                    let c = src[(row - src_y0) * sw + col];
                    let weight = wx * wy;
                    for (s, v) in acc.iter_mut().zip(c) {
                        *s = weight.mul_add(v, *s);
                    }
                }
            }
            dst[(r - r0) * dw + x] = acc;
        }
    }
}

/// Copies the device `rows × cols` of the nearest semantic level below
/// the trailing `count` looked-through levels into `out` and composites
/// those levels over it as each would pop at full opacity — the oracle's
/// `flattened` — and returns the semantic level's space. Every
/// looked-through level is `Normal`-blended and stored in the root's
/// linear space (layers never sit inside an encoded group scope), so
/// each composites source-over.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn flatten(
    band: &Band<'_>,
    stack: &[Plane],
    count: usize,
    (d0, d1): (usize, usize),
    (c0, c1): (usize, usize),
    out: &mut [[f32; 4]],
) -> Result<cherenkov::BlendSpace, cherenkov::RenderError> {
    if count > stack.len() {
        return Err(cherenkov::RenderError::Render(
            "backdrop capture flatten underflow".into(),
        ));
    }
    let (w, cw) = (band.w, c1 - c0);
    let base = stack.len() - count;
    // The nearest semantic level: the framebuffer when every live level
    // is looked through, else the level below the flattened ones.
    let (src, space): (&[[f32; 4]], _) = if base == 0 {
        (band.fb, band.space)
    } else {
        (&stack[base - 1].buf, stack[base - 1].space)
    };
    for row in d0..d1 {
        let dst = &mut out[(row - d0) * cw..(row - d0) * cw + cw];
        dst.copy_from_slice(&src[(row - band.y0) * w + c0..(row - band.y0) * w + c0 + cw]);
    }
    for level in &stack[base..] {
        for row in d0..d1 {
            for px in 0..cw {
                let dst = &mut out[(row - d0) * cw + px];
                *dst = src_over(*dst, level.buf[(row - band.y0) * w + c0 + px]);
            }
        }
    }
    Ok(space)
}

/// Capture texel `i`'s device span `[i/s, (i+1)/s)` at scale `s`, clipped
/// to `[0, end)`.
#[expect(
    clippy::cast_precision_loss,
    reason = "texel indices and surface sizes are far below 2^53"
)]
fn span(i: usize, s: f64, end: usize) -> (f64, f64) {
    (i as f64 / s, ((i + 1) as f64 / s).min(end as f64))
}

/// Device pixels a reduced capture resolves from.
#[derive(Clone, Copy)]
struct Resolved<'a> {
    /// The pixels, `width` per row.
    src: &'a [[f32; 4]],
    /// The device position of `src[0]`.
    origin: (usize, usize),
    /// Row stride.
    width: usize,
}

/// One axis of the resolve's box: each device pixel under texel `i`'s
/// span at scale `s`, clipped to `[0, end)`, with its overlap weight.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "spans lie inside the surface; weights are in [0, 1]"
)]
fn taps(i: usize, s: f64, end: usize) -> impl Iterator<Item = (usize, f32)> {
    let (lo, hi) = span(i, s, end);
    let len = hi - lo;
    (lo.floor() as usize..hi.ceil() as usize).map(move |k| {
        let k0 = k as f64;
        (k, (((k0 + 1.0).min(hi) - k0.max(lo)) / len) as f32)
    })
}

/// Resolves `from` onto the capture grid at scale `s`: `out` receives
/// `width` texels per row starting at texel `(tx, ty)`, each the
/// area-weighted mean of the device pixels under its span clipped to
/// `extent` — rows across first into `across` (`from`'s rows × `width`),
/// then down.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level so mul_add is one instruction"
)]
#[inline(always)]
fn resolve(
    from: Resolved<'_>,
    (across, out): (&mut [[f32; 4]], &mut [[f32; 4]]),
    (tx, ty, width): (usize, usize, usize),
    extent: (usize, usize),
    s: f64,
) {
    let (ox, oy) = from.origin;
    for (src, dst) in from
        .src
        .chunks_exact(from.width)
        .zip(across.chunks_exact_mut(width))
    {
        for (i, texel) in dst.iter_mut().enumerate() {
            let mut acc = [0.0f32; 4];
            for (k, weight) in taps(tx + i, s, extent.0) {
                for (a, c) in acc.iter_mut().zip(src[k - ox]) {
                    *a = weight.mul_add(c, *a);
                }
            }
            *texel = acc;
        }
    }
    for (j, dst) in out.chunks_exact_mut(width).enumerate() {
        for (i, texel) in dst.iter_mut().enumerate() {
            let mut acc = [0.0f32; 4];
            for (k, weight) in taps(ty + j, s, extent.1) {
                for (a, c) in acc.iter_mut().zip(across[(k - oy) * width + i]) {
                    *a = weight.mul_add(c, *a);
                }
            }
            *texel = acc;
        }
    }
}

/// One band's rasterization state.
struct Band<'a> {
    /// The band's framebuffer rows.
    fb: &'a mut [[f32; 4]],
    /// Surface width.
    w: usize,
    /// Device y of the band's first row.
    y0: usize,
    /// The space the framebuffer stores (`Linear` for the surface, the
    /// scope's declared space inside a filtered scope).
    space: cherenkov::BlendSpace,
}

/// Target pixel storage (`[f32; 4]` band buffer or direct `[half::f16; 4]`
/// output) for solid-colour analytic shape and coverage shading.
trait PixelTarget: Copy {
    type Stored: Copy;

    fn pack_stored(linear: [f32; 4]) -> Self::Stored;

    #[expect(
        clippy::too_many_arguments,
        reason = "precomputed solid-colour blend registers"
    )]
    fn blend_one<S: Simd>(
        &mut self,
        simd: S,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov: f32,
    );

    #[expect(
        clippy::too_many_arguments,
        reason = "precomputed solid-colour span registers"
    )]
    fn fill_full_span<S: Simd>(
        simd: S,
        dst: &mut [Self],
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        opaque: bool,
        inv_s: f32,
        inv_a: f32x4<S>,
    );

    #[expect(
        clippy::too_many_arguments,
        reason = "precomputed solid-colour span registers"
    )]
    fn composite_uniform<S: Simd>(
        simd: S,
        dst: &mut [Self],
        cov: f32,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        inv_a: f32x4<S>,
    );

    #[expect(
        clippy::too_many_arguments,
        reason = "precomputed solid-colour span registers"
    )]
    fn blend_four<S: Simd>(
        simd: S,
        dst: &mut [Self; 4],
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov4: f32x4<S>,
    );

    #[expect(
        clippy::too_many_arguments,
        reason = "precomputed solid-colour span registers"
    )]
    fn composite_source<S: Simd, C: Source>(
        simd: S,
        dst: &mut [Self],
        cov: C,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
    );
}

/// Blends `dst[i] = scaled + dst[i] * inv` over an `f16` span in full `f32`
/// precision, processing 4 pixels (32 bytes) per iteration on `aarch64`.
#[expect(
    clippy::too_many_lines,
    reason = "inline aarch64 NEON 4-pixel, 2-pixel, and 1-pixel tails stay together"
)]
#[inline]
fn blend_f16_uniform<S: Simd>(
    simd: S,
    dst: &mut [[half::f16; 4]],
    scaled_arr: &[f32; 4],
    inv_s: f32,
) {
    #[cfg(target_arch = "aarch64")]
    {
        let _ = simd;
        let quads = dst.len() / 4;
        if quads > 0 {
            let dst_ptr = dst.as_mut_ptr();
            // SAFETY: `dst` holds at least `quads * 4` `[f16; 4]` pixels (`quads * 32` bytes)
            // and `scaled_arr` is 16 bytes (4 × f32); all instructions are ARMv8.0-A NEON.
            unsafe {
                std::arch::asm!(
                    "ldr q6, [{sc}]",
                    "dup v7.4s, {inv:v}.s[0]",
                    "2:",
                    "ldp q0, q1, [{dst}]",
                    "fcvtl  v2.4s, v0.4h",
                    "fcvtl2 v3.4s, v0.8h",
                    "fcvtl  v4.4s, v1.4h",
                    "fcvtl2 v5.4s, v1.8h",
                    "fmul v2.4s, v2.4s, v7.4s",
                    "fmul v3.4s, v3.4s, v7.4s",
                    "fmul v4.4s, v4.4s, v7.4s",
                    "fmul v5.4s, v5.4s, v7.4s",
                    "fadd v2.4s, v2.4s, v6.4s",
                    "fadd v3.4s, v3.4s, v6.4s",
                    "fadd v4.4s, v4.4s, v6.4s",
                    "fadd v5.4s, v5.4s, v6.4s",
                    "fcvtn  v0.4h, v2.4s",
                    "fcvtn2 v0.8h, v3.4s",
                    "fcvtn  v1.4h, v4.4s",
                    "fcvtn2 v1.8h, v5.4s",
                    "stp q0, q1, [{dst}], #32",
                    "subs {n}, {n}, #1",
                    "b.ne 2b",
                    sc = in(reg) scaled_arr.as_ptr(),
                    inv = in(vreg) inv_s,
                    dst = inout(reg) dst_ptr => _,
                    n = inout(reg) quads => _,
                    out("v0") _,
                    out("v1") _,
                    out("v2") _,
                    out("v3") _,
                    out("v4") _,
                    out("v5") _,
                    out("v6") _,
                    out("v7") _,
                    options(nostack),
                );
            }
        }
        let mut rem = &mut dst[quads * 4..];
        if rem.len() >= 2 {
            let dst_ptr = rem.as_mut_ptr();
            // SAFETY: `rem` holds at least 2 `[f16; 4]` pixels (16 bytes).
            unsafe {
                std::arch::asm!(
                    "ldr q0, [{dst}]",
                    "ldr q1, [{sc}]",
                    "dup v2.4s, {inv:v}.s[0]",
                    "fcvtl  v3.4s, v0.4h",
                    "fcvtl2 v4.4s, v0.8h",
                    "fmul v3.4s, v3.4s, v2.4s",
                    "fmul v4.4s, v4.4s, v2.4s",
                    "fadd v3.4s, v3.4s, v1.4s",
                    "fadd v4.4s, v4.4s, v1.4s",
                    "fcvtn  v0.4h, v3.4s",
                    "fcvtn2 v0.8h, v4.4s",
                    "str q0, [{dst}]",
                    sc = in(reg) scaled_arr.as_ptr(),
                    inv = in(vreg) inv_s,
                    dst = in(reg) dst_ptr,
                    out("v0") _,
                    out("v1") _,
                    out("v2") _,
                    out("v3") _,
                    out("v4") _,
                    options(nostack),
                );
            }
            rem = &mut rem[2..];
        }
        if let Some(p) = rem.first_mut() {
            // SAFETY: `p` is 8 bytes (4 × f16) and `scaled_arr` is 16 bytes (4 × f32).
            unsafe {
                std::arch::asm!(
                    "ldr d0, [{dst}]",
                    "ldr q1, [{sc}]",
                    "fcvtl v0.4s, v0.4h",
                    "dup v2.4s, {inv:v}.s[0]",
                    "fmul v0.4s, v0.4s, v2.4s",
                    "fadd v0.4s, v0.4s, v1.4s",
                    "fcvtn v0.4h, v0.4s",
                    "str d0, [{dst}]",
                    dst = in(reg) p.as_mut_ptr(),
                    sc = in(reg) scaled_arr.as_ptr(),
                    inv = in(vreg) inv_s,
                    out("v0") _,
                    out("v1") _,
                    out("v2") _,
                    options(nostack),
                );
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let scaled_vec = f32x4::load_array(simd, *scaled_arr);
        let inv_vec = simd.splat_f32x4(inv_s);
        for p in dst.iter_mut() {
            let d = f32x4::load_array(
                simd,
                [
                    f32::from(p[0]),
                    f32::from(p[1]),
                    f32::from(p[2]),
                    f32::from(p[3]),
                ],
            );
            let arr = simd
                .add_f32x4(scaled_vec, simd.mul_f32x4(d, inv_vec))
                .to_array();
            *p = [
                half::f16::from_f32(arr[0]),
                half::f16::from_f32(arr[1]),
                half::f16::from_f32(arr[2]),
                half::f16::from_f32(arr[3]),
            ];
        }
    }
}

impl PixelTarget for [f32; 4] {
    type Stored = [f32; 4];

    #[inline]
    fn pack_stored(linear: [f32; 4]) -> Self::Stored {
        linear
    }

    #[expect(
        clippy::inline_always,
        clippy::float_cmp,
        clippy::suboptimal_flops,
        reason = "compiled under dispatched SIMD level; exact 1.0 enables direct store and avoids libm fmaf on baseline x86_64"
    )]
    #[inline(always)]
    fn blend_one<S: Simd>(
        &mut self,
        simd: S,
        stored: Self::Stored,
        _stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov: f32,
    ) {
        if opaque && cov == 1.0 {
            *self = stored;
        } else {
            let scaled = simd.mul_f32x4(stored_vec, simd.splat_f32x4(cov));
            let inv = simd.splat_f32x4(1.0 - sa * cov);
            *self = simd
                .add_f32x4(scaled, simd.mul_f32x4(f32x4::load_array(simd, *self), inv))
                .to_array();
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn fill_full_span<S: Simd>(
        simd: S,
        dst: &mut [Self],
        _stored: Self::Stored,
        _stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        opaque: bool,
        _inv_s: f32,
        inv_a: f32x4<S>,
    ) {
        fill_full_span(simd, dst, stored_vec, opaque, inv_a);
    }

    #[expect(
        clippy::inline_always,
        clippy::float_cmp,
        reason = "compiled under dispatched SIMD level; exact 1.0 enables direct store"
    )]
    #[inline(always)]
    fn composite_uniform<S: Simd>(
        simd: S,
        dst: &mut [Self],
        cov: f32,
        _stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        _sa: f32,
        opaque: bool,
        inv_a: f32x4<S>,
    ) {
        if cov == 1.0 {
            fill_full_span(simd, dst, stored_vec, opaque, inv_a);
        } else {
            let full_clip = ClipRun::new(None, dst.len(), 0, 0);
            composite_solid_in::<S, _, false>(
                simd,
                dst,
                super::coverage::Uniform(cov),
                full_clip,
                *stored_arr,
            );
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn blend_four<S: Simd>(
        simd: S,
        dst: &mut [Self; 4],
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov4: f32x4<S>,
    ) {
        let cs = cov4.to_array();
        for j in 0..4 {
            if cs[j] > 0.0 {
                dst[j].blend_one(simd, stored, stored_arr, stored_vec, sa, opaque, cs[j]);
            }
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn composite_source<S: Simd, C: Source>(
        simd: S,
        dst: &mut [Self],
        cov: C,
        _stored: Self::Stored,
        stored_arr: &[f32; 4],
        _stored_vec: f32x4<S>,
        _sa: f32,
        _opaque: bool,
    ) {
        let full_clip = ClipRun::new(None, dst.len(), 0, 0);
        composite_solid_in::<S, C, false>(simd, dst, cov, full_clip, *stored_arr);
    }
}

impl PixelTarget for [half::f16; 4] {
    type Stored = [half::f16; 4];

    #[inline]
    fn pack_stored(linear: [f32; 4]) -> Self::Stored {
        [
            half::f16::from_f32(linear[0]),
            half::f16::from_f32(linear[1]),
            half::f16::from_f32(linear[2]),
            half::f16::from_f32(linear[3]),
        ]
    }

    #[expect(
        clippy::inline_always,
        clippy::float_cmp,
        clippy::suboptimal_flops,
        reason = "compiled under dispatched SIMD level; exact 1.0 enables direct store and avoids libm fmaf on baseline x86_64"
    )]
    #[inline(always)]
    fn blend_one<S: Simd>(
        &mut self,
        simd: S,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov: f32,
    ) {
        if opaque && cov == 1.0 {
            *self = stored;
            return;
        }
        let inv_s = 1.0 - sa * cov;
        #[cfg(target_arch = "aarch64")]
        {
            let _ = (simd, stored_vec);
            // SAFETY: `self` is 8 bytes (4 × f16) and `stored_arr` is 16 bytes (4 × f32);
            // `fcvtl`, indexed `fmul`/`fmla` (on `vreg_low16`), and `fcvtn` are mandatory
            // ARMv8.0-A NEON instructions.
            unsafe {
                let st_v = std::arch::aarch64::vld1q_f32(stored_arr.as_ptr());
                std::arch::asm!(
                    "ldr {tmp:d}, [{dst}]",
                    "fcvtl {tmp:v}.4s, {tmp:v}.4h",
                    "fmul {tmp:v}.4s, {tmp:v}.4s, {inv:v}.s[0]",
                    "fmla {tmp:v}.4s, {st:v}.4s, {cov:v}.s[0]",
                    "fcvtn {tmp:v}.4h, {tmp:v}.4s",
                    "str {tmp:d}, [{dst}]",
                    dst = in(reg) self.as_mut_ptr(),
                    st = in(vreg) st_v,
                    cov = in(vreg_low16) cov,
                    inv = in(vreg_low16) inv_s,
                    tmp = out(vreg) _,
                    options(nostack),
                );
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = stored_arr;
            let scaled = simd.mul_f32x4(stored_vec, simd.splat_f32x4(cov));
            let inv = simd.splat_f32x4(inv_s);
            let d = f32x4::load_array(
                simd,
                [
                    f32::from(self[0]),
                    f32::from(self[1]),
                    f32::from(self[2]),
                    f32::from(self[3]),
                ],
            );
            let arr = simd.add_f32x4(scaled, simd.mul_f32x4(d, inv)).to_array();
            *self = Self::pack_stored(arr);
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn fill_full_span<S: Simd>(
        simd: S,
        dst: &mut [Self],
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        _stored_vec: f32x4<S>,
        opaque: bool,
        inv_s: f32,
        _inv_a: f32x4<S>,
    ) {
        if opaque {
            fill_f16_span(dst, stored);
        } else {
            blend_f16_uniform(simd, dst, stored_arr, inv_s);
        }
    }

    #[expect(
        clippy::inline_always,
        clippy::float_cmp,
        clippy::suboptimal_flops,
        reason = "compiled under dispatched SIMD level; exact 1.0 enables direct store and avoids libm fmaf on baseline x86_64"
    )]
    #[inline(always)]
    fn composite_uniform<S: Simd>(
        simd: S,
        dst: &mut [Self],
        cov: f32,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        _inv_a: f32x4<S>,
    ) {
        if cov == 1.0 {
            if opaque {
                fill_f16_span(dst, stored);
            } else {
                blend_f16_uniform(simd, dst, stored_arr, 1.0 - sa);
            }
        } else {
            let scaled = simd.mul_f32x4(stored_vec, simd.splat_f32x4(cov)).to_array();
            blend_f16_uniform(simd, dst, &scaled, 1.0 - sa * cov);
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn blend_four<S: Simd>(
        simd: S,
        dst: &mut [Self; 4],
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
        cov4: f32x4<S>,
    ) {
        #[cfg(target_arch = "aarch64")]
        {
            let _ = (stored, stored_vec, opaque);
            let cov_arr = cov4.to_array();
            let inv_arr = (f32x4::splat(simd, 1.0) - cov4 * f32x4::splat(simd, sa)).to_array();
            // SAFETY: `dst` is 32 bytes (4 × [f16; 4]), `stored_arr`/`cov_arr`/`inv_arr` are
            // 16 bytes (4 × f32); all instructions are mandatory ARMv8.0-A NEON.
            // Using explicit `vreg_low16` for indexed operands (`cov`, `inv`) satisfies the
            // AArch64 encoding constraint for `.s[lane]` (`v0..v15`).
            unsafe {
                let st_v = std::arch::aarch64::vld1q_f32(stored_arr.as_ptr());
                let cov_v = std::arch::aarch64::vld1q_f32(cov_arr.as_ptr());
                let inv_v = std::arch::aarch64::vld1q_f32(inv_arr.as_ptr());
                std::arch::asm!(
                    "ldp {t0:q}, {t1:q}, [{dst}]",
                    "fcvtl  {p0:v}.4s, {t0:v}.4h",
                    "fcvtl2 {p1:v}.4s, {t0:v}.8h",
                    "fcvtl  {p2:v}.4s, {t1:v}.4h",
                    "fcvtl2 {p3:v}.4s, {t1:v}.8h",
                    "fmul {p0:v}.4s, {p0:v}.4s, {inv:v}.s[0]",
                    "fmul {p1:v}.4s, {p1:v}.4s, {inv:v}.s[1]",
                    "fmul {p2:v}.4s, {p2:v}.4s, {inv:v}.s[2]",
                    "fmul {p3:v}.4s, {p3:v}.4s, {inv:v}.s[3]",
                    "fmla {p0:v}.4s, {st:v}.4s, {cov:v}.s[0]",
                    "fmla {p1:v}.4s, {st:v}.4s, {cov:v}.s[1]",
                    "fmla {p2:v}.4s, {st:v}.4s, {cov:v}.s[2]",
                    "fmla {p3:v}.4s, {st:v}.4s, {cov:v}.s[3]",
                    "fcvtn  {t0:v}.4h, {p0:v}.4s",
                    "fcvtn2 {t0:v}.8h, {p1:v}.4s",
                    "fcvtn  {t1:v}.4h, {p2:v}.4s",
                    "fcvtn2 {t1:v}.8h, {p3:v}.4s",
                    "stp {t0:q}, {t1:q}, [{dst}]",
                    dst = in(reg) dst.as_mut_ptr(),
                    st = in(vreg) st_v,
                    cov = in(vreg_low16) cov_v,
                    inv = in(vreg_low16) inv_v,
                    t0 = out(vreg) _,
                    t1 = out(vreg) _,
                    p0 = out(vreg) _,
                    p1 = out(vreg) _,
                    p2 = out(vreg) _,
                    p3 = out(vreg) _,
                    options(nostack),
                );
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let cs = cov4.to_array();
            for j in 0..4 {
                if cs[j] > 0.0 {
                    dst[j].blend_one(simd, stored, stored_arr, stored_vec, sa, opaque, cs[j]);
                }
            }
        }
    }

    #[expect(clippy::inline_always, reason = "compiled under dispatched SIMD level")]
    #[inline(always)]
    fn composite_source<S: Simd, C: Source>(
        simd: S,
        dst: &mut [Self],
        cov: C,
        stored: Self::Stored,
        stored_arr: &[f32; 4],
        stored_vec: f32x4<S>,
        sa: f32,
        opaque: bool,
    ) {
        for (i, p) in dst.iter_mut().enumerate() {
            let c = cov.at(i);
            if c > 0.0 {
                p.blend_one(simd, stored, stored_arr, stored_vec, sa, opaque, c);
            }
        }
    }
}

/// Fills a full-coverage (`cov = 1.0`) solid span using a register-held SIMD
/// vector directly, avoiding per-row `composite_solid_in` dispatch overhead.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level inside analytic shape loops"
)]
#[inline(always)]
fn fill_full_span<S: Simd>(
    simd: S,
    dst: &mut [[f32; 4]],
    stored_vec: f32x4<S>,
    opaque: bool,
    inv_a: f32x4<S>,
) {
    if opaque {
        let stored = stored_vec.to_array();
        let (blocks, tail) = dst.as_chunks_mut::<4>();
        if !blocks.is_empty() {
            let planes = [
                simd.splat_f32x4(stored[0]),
                simd.splat_f32x4(stored[1]),
                simd.splat_f32x4(stored[2]),
                simd.splat_f32x4(stored[3]),
            ];
            for block in blocks {
                store_solid_block(planes, block);
            }
        }
        for p in tail {
            *p = stored;
        }
    } else {
        for p in dst.iter_mut() {
            *p = simd
                .add_f32x4(
                    stored_vec,
                    simd.mul_f32x4(f32x4::load_array(simd, *p), inv_a),
                )
                .to_array();
        }
    }
}

/// Horizontal overlap coverage of pixel `[px, px + 1]` against 4 sub-row
/// intervals `[xl, xr]` held in SIMD lanes (empty sub-rows satisfy `xl >= xr`).
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level inside analytic shape loops"
)]
#[inline(always)]
fn subrow4_cov<S: Simd>(simd: S, px: f32, xl: f32x4<S>, xr: f32x4<S>) -> f32 {
    let p0 = f32x4::splat(simd, px);
    let p1 = f32x4::splat(simd, px + 1.0);
    let zero = f32x4::splat(simd, 0.0);
    let ov = (p1.min(xr) - p0.max(xl)).max(zero).to_array();
    (ov[0] + ov[1] + ov[2] + ov[3]) * 0.25
}

/// 4-pixel vertical SIMD subrow4 coverage for `[px0, px0+1, px0+2, px0+3]`.
#[expect(
    clippy::inline_always,
    reason = "compiled under the dispatched CPU level inside analytic shape loops"
)]
#[inline(always)]
fn subrow4_cov_4<S: Simd>(simd: S, px0: f32, la: [f32; 4], ra: [f32; 4]) -> f32x4<S> {
    let ramp = f32x4::load_array(simd, [0.0, 1.0, 2.0, 3.0]);
    let p0 = f32x4::splat(simd, px0) + ramp;
    let p1 = p0 + f32x4::splat(simd, 1.0);
    let zero = f32x4::splat(simd, 0.0);
    let mut sum = zero;
    for k in 0..4 {
        if ra[k] > la[k] {
            let hi = p1.min(f32x4::splat(simd, ra[k]));
            let lo = p0.max(f32x4::splat(simd, la[k]));
            sum += (hi - lo).max(zero);
        }
    }
    sum * f32x4::splat(simd, 0.25)
}

/// Shades a single 4-subrow span `(xl, xr)` (with `xl >= xr` on empty sub-rows)
/// into `row_dst[clip_x0..clip_x1]`, using `P::fill_full_span` for interior
/// pixels and 4-lane SIMD overlap for left/right AA edge pixels.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    clippy::inline_always,
    reason = "clamped surface pixel indices fit usize/i32 and f32; compiled under dispatched SIMD level"
)]
#[inline(always)]
fn shade_subrow4_span<S: Simd, P: PixelTarget>(
    simd: S,
    row_dst: &mut [P],
    xl: f32x4<S>,
    xr: f32x4<S>,
    clip_x0: usize,
    clip_x1: usize,
    packed: P::Stored,
    stored: &[f32; 4],
    stored_vec: f32x4<S>,
    sa: f32,
    opaque: bool,
    inv_a: f32x4<S>,
) {
    let la = xl.to_array();
    let ra = xr.to_array();
    let mut min_l = f32::INFINITY;
    let mut max_r = f32::NEG_INFINITY;
    let mut max_l = f32::NEG_INFINITY;
    let mut min_r = f32::INFINITY;
    let mut active = 0u32;
    for k in 0..4 {
        if ra[k] > la[k] {
            min_l = min_l.min(la[k]);
            max_r = max_r.max(ra[k]);
            max_l = max_l.max(la[k]);
            min_r = min_r.min(ra[k]);
            active += 1;
        }
    }
    if active == 0 {
        return;
    }
    let x_lo = (min_l.floor() as i32).clamp(clip_x0 as i32, clip_x1 as i32) as usize;
    let x_hi = (max_r.ceil() as i32).clamp(x_lo as i32, clip_x1 as i32) as usize;
    let (in_lo, in_hi) = if active == 4 && max_l < min_r {
        let a = (max_l.ceil() as i32).clamp(x_lo as i32, x_hi as i32) as usize;
        let b = (min_r.floor() as i32).clamp(a as i32, x_hi as i32) as usize;
        (a, b)
    } else {
        (x_hi, x_hi)
    };
    {
        let (chunks, rem) = row_dst[x_lo..in_lo].as_chunks_mut::<4>();
        for (ci, chunk) in chunks.iter_mut().enumerate() {
            let cov4 = subrow4_cov_4(simd, (x_lo + ci * 4) as f32, la, ra);
            P::blend_four(simd, chunk, packed, stored, stored_vec, sa, opaque, cov4);
        }
        let base = x_lo + chunks.len() * 4;
        for (off, p) in rem.iter_mut().enumerate() {
            let cov = subrow4_cov(simd, (base + off) as f32, xl, xr);
            if cov > 0.0 {
                p.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
            }
        }
    }
    if in_lo < in_hi {
        P::fill_full_span(
            simd,
            &mut row_dst[in_lo..in_hi],
            packed,
            stored,
            stored_vec,
            opaque,
            1.0 - sa,
            inv_a,
        );
    }
    {
        let (chunks, rem) = row_dst[in_hi..x_hi].as_chunks_mut::<4>();
        for (ci, chunk) in chunks.iter_mut().enumerate() {
            let cov4 = subrow4_cov_4(simd, (in_hi + ci * 4) as f32, la, ra);
            P::blend_four(simd, chunk, packed, stored, stored_vec, sa, opaque, cov4);
        }
        let base = in_hi + chunks.len() * 4;
        for (off, p) in rem.iter_mut().enumerate() {
            let cov = subrow4_cov(simd, (base + off) as f32, xl, xr);
            if cov > 0.0 {
                p.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
            }
        }
    }
}

/// Branchless 4-pixel exact trapezoid coverage right of a non-vertical edge
/// (`inv_w > 0.0`, `w = hi - lo`, `inv_w = 1.0 / w`).
#[expect(
    clippy::inline_always,
    reason = "compiled under dispatched SIMD loop; bounded pixel coordinates never overflow f32"
)]
#[inline(always)]
fn area_right_of_edge_inv_4<S: Simd>(simd: S, px0: f32, lo: f32, w: f32, inv_w: f32) -> f32x4<S> {
    let ramp = f32x4::load_array(simd, [0.0, 1.0, 2.0, 3.0]);
    let d0 = f32x4::splat(simd, px0 - lo) + ramp;
    let d1 = d0 + f32x4::splat(simd, 1.0);
    let zero = f32x4::splat(simd, 0.0);
    let wv = f32x4::splat(simd, w);
    let u0 = d0.max(zero).min(wv);
    let u1 = d1.max(zero).min(wv);
    let half = f32x4::splat(simd, 0.5);
    let mid = (u0 + u1) * half;
    (d1 - mid).mul_add(u1 - u0, u0) * f32x4::splat(simd, inv_w)
}

/// Exact area of `{(x, t) ∈ [px, px + 1] × [0, 1] : x >= lerp(x0, x1, t)}`,
/// where `lo = x0.min(x1)`, `hi = x0.max(x1)`, `w = hi - lo`, and
/// `inv_w = if w > 1e-6 { 1.0 / w } else { 0.0 }`.
#[expect(
    clippy::inline_always,
    reason = "compiled under dispatched SIMD loop; bounded pixel coordinates never overflow f32"
)]
#[inline(always)]
fn area_right_of_edge_inv(px: f32, lo: f32, hi: f32, w: f32, inv_w: f32) -> f32 {
    if px >= hi {
        return 1.0;
    }
    if px + 1.0 <= lo {
        return 0.0;
    }
    if inv_w == 0.0 {
        return (px + 1.0 - f32::midpoint(lo, hi)).clamp(0.0, 1.0);
    }
    let u0 = (px - lo).clamp(0.0, w);
    let u1 = (px + 1.0 - lo).clamp(0.0, w);
    ((px + 1.0 - lo) - f32::midpoint(u0, u1)).mul_add(u1 - u0, u0) * inv_w
}

/// Shades one horizontal row bounded by a monotonic left edge `[l0, l1]` and
/// right edge `[r0, r1]` with precomputed edge reciprocal widths.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    clippy::inline_always,
    reason = "clamped surface pixel indices fit usize/i32 and f32; inlined under dispatched SIMD loop"
)]
#[inline(always)]
fn shade_trapezoid_span<S: Simd, P: PixelTarget>(
    simd: S,
    row: &mut [P],
    clip_x0: usize,
    clip_x1: usize,
    l0: f32,
    l1: f32,
    lw: f32,
    l_inv_w: f32,
    r0: f32,
    r1: f32,
    rw: f32,
    r_inv_w: f32,
    packed: P::Stored,
    stored: &[f32; 4],
    stored_vec: f32x4<S>,
    sa: f32,
    opaque: bool,
    inv_a: f32x4<S>,
) {
    let x_lo = (l0.floor() as i32).clamp(clip_x0 as i32, clip_x1 as i32) as usize;
    let x_hi = (r1.ceil() as i32).clamp(x_lo as i32, clip_x1 as i32) as usize;
    let in_lo = (l1.ceil() as i32).clamp(x_lo as i32, x_hi as i32) as usize;
    let in_hi = (r0.floor() as i32).clamp(in_lo as i32, x_hi as i32) as usize;
    if l1 <= r0 {
        if l_inv_w != 0.0 && in_lo - x_lo >= 4 {
            let (chunks, rem) = row[x_lo..in_lo].as_chunks_mut::<4>();
            for (ci, chunk) in chunks.iter_mut().enumerate() {
                let cov4 = area_right_of_edge_inv_4(simd, (x_lo + ci * 4) as f32, l0, lw, l_inv_w);
                P::blend_four(simd, chunk, packed, stored, stored_vec, sa, opaque, cov4);
            }
            let base = x_lo + chunks.len() * 4;
            for (i, dst_px) in rem.iter_mut().enumerate() {
                let cov = area_right_of_edge_inv((base + i) as f32, l0, l1, lw, l_inv_w);
                if cov > 0.0 {
                    dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
                }
            }
        } else {
            for (i, dst_px) in row[x_lo..in_lo].iter_mut().enumerate() {
                let cov = area_right_of_edge_inv((x_lo + i) as f32, l0, l1, lw, l_inv_w);
                if cov > 0.0 {
                    dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
                }
            }
        }
        if in_lo < in_hi {
            P::fill_full_span(
                simd,
                &mut row[in_lo..in_hi],
                packed,
                stored,
                stored_vec,
                opaque,
                1.0 - sa,
                inv_a,
            );
        }
        if r_inv_w != 0.0 && x_hi - in_hi >= 4 {
            let one = f32x4::splat(simd, 1.0);
            let (chunks, rem) = row[in_hi..x_hi].as_chunks_mut::<4>();
            for (ci, chunk) in chunks.iter_mut().enumerate() {
                let cov4 =
                    one - area_right_of_edge_inv_4(simd, (in_hi + ci * 4) as f32, r0, rw, r_inv_w);
                P::blend_four(simd, chunk, packed, stored, stored_vec, sa, opaque, cov4);
            }
            let base = in_hi + chunks.len() * 4;
            for (i, dst_px) in rem.iter_mut().enumerate() {
                let cov = 1.0 - area_right_of_edge_inv((base + i) as f32, r0, r1, rw, r_inv_w);
                if cov > 0.0 {
                    dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
                }
            }
        } else {
            for (i, dst_px) in row[in_hi..x_hi].iter_mut().enumerate() {
                let cov = 1.0 - area_right_of_edge_inv((in_hi + i) as f32, r0, r1, rw, r_inv_w);
                if cov > 0.0 {
                    dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
                }
            }
        }
    } else if l_inv_w != 0.0 && r_inv_w != 0.0 && x_hi - x_lo >= 4 {
        let zero = f32x4::splat(simd, 0.0);
        let one = f32x4::splat(simd, 1.0);
        let (chunks, rem) = row[x_lo..x_hi].as_chunks_mut::<4>();
        for (ci, chunk) in chunks.iter_mut().enumerate() {
            let pxf = (x_lo + ci * 4) as f32;
            let cov4 = (area_right_of_edge_inv_4(simd, pxf, l0, lw, l_inv_w)
                - area_right_of_edge_inv_4(simd, pxf, r0, rw, r_inv_w))
            .max(zero)
            .min(one);
            P::blend_four(simd, chunk, packed, stored, stored_vec, sa, opaque, cov4);
        }
        let base = x_lo + chunks.len() * 4;
        for (i, dst_px) in rem.iter_mut().enumerate() {
            let pxf = (base + i) as f32;
            let cov = (area_right_of_edge_inv(pxf, l0, l1, lw, l_inv_w)
                - area_right_of_edge_inv(pxf, r0, r1, rw, r_inv_w))
            .clamp(0.0, 1.0);
            if cov > 0.0 {
                dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
            }
        }
    } else {
        for (i, dst_px) in row[x_lo..x_hi].iter_mut().enumerate() {
            let pxf = (x_lo + i) as f32;
            let cov = (area_right_of_edge_inv(pxf, l0, l1, lw, l_inv_w)
                - area_right_of_edge_inv(pxf, r0, r1, rw, r_inv_w))
            .clamp(0.0, 1.0);
            if cov > 0.0 {
                dst_px.blend_one(simd, packed, stored, stored_vec, sa, opaque, cov);
            }
        }
    }
}

/// Analytically shades a solid-colour axis-aligned rectangle `[x0, y0, x1, y1]`
/// into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_rect_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    rect: [f32; 4],
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let [mut rx0, mut ry0, mut rx1, mut ry1] = rect;
    if let Some(cr) = clip_rect {
        rx0 = rx0.max(cr.x0.max(0) as f32);
        ry0 = ry0.max(cr.y0.max(0) as f32);
        rx1 = rx1.min(cr.x1.max(0) as f32);
        ry1 = ry1.min(cr.y1.max(0) as f32);
    }
    rx0 = rx0.clamp(0.0, w as f32);
    rx1 = rx1.clamp(0.0, w as f32);
    let band_y0_f = band_y0 as f32;
    let band_y1_f = (band_y0 + bh) as f32;
    ry0 = ry0.clamp(band_y0_f, band_y1_f);
    ry1 = ry1.clamp(band_y0_f, band_y1_f);
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    let y_start = ry0.floor() as usize;
    let y_end = (ry1.ceil() as usize).min(band_y0 + bh);
    let x_start = rx0.floor() as usize;
    let x_end = (rx1.ceil() as usize).min(w);
    if y_start >= y_end || x_start >= x_end {
        return;
    }
    let single_col = x_start + 1 == x_end;
    let left_frac = if single_col {
        rx1 - rx0
    } else if rx0 > x_start as f32 {
        (x_start + 1) as f32 - rx0
    } else {
        0.0
    };
    let right_frac = if !single_col && rx1 < x_end as f32 {
        rx1 - (x_end - 1) as f32
    } else {
        0.0
    };
    let mid_x0 = if left_frac > 0.0 {
        x_start + 1
    } else {
        x_start
    };
    let mid_x1 = if right_frac > 0.0 { x_end - 1 } else { x_end };
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            for py in y_start..y_end {
                let row_cov = ((py + 1) as f32).min(ry1) - (py as f32).max(ry0);
                if row_cov <= 0.0 {
                    continue;
                }
                let row_off = (py - band_y0) * w;
                if single_col {
                    dst[row_off + x_start].blend_one(
                        simd,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        row_cov * left_frac,
                    );
                } else {
                    if left_frac > 0.0 {
                        dst[row_off + x_start].blend_one(
                            simd,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            row_cov * left_frac,
                        );
                    }
                    if mid_x0 < mid_x1 {
                        P::composite_uniform(
                            simd,
                            &mut dst[row_off + mid_x0..row_off + mid_x1],
                            row_cov,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                    }
                    if right_frac > 0.0 {
                        dst[row_off + x_end - 1].blend_one(
                            simd,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            row_cov * right_frac,
                        );
                    }
                }
            }
        },
    );
}

/// Analytically shades a solid-colour axis-aligned ellipse `[cx, cy, rx, ry]`
/// into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize/i32 and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_ellipse_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    ellipse: [f32; 4],
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        y_start = y_start.max(rect.y0.max(0) as usize);
        y_end = y_end.min(rect.y1.max(0) as usize);
        clip_x0 = clip_x0.max(rect.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let [cx, cy, rx, ry] = ellipse;
    let inv_ry = 1.0 / ry;
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            let sub4 = f32x4::load_array(simd, [0.125, 0.375, 0.625, 0.875]);
            let center_x = f32x4::splat(simd, cx);
            let center_y = f32x4::splat(simd, cy);
            let rad_x = f32x4::splat(simd, rx);
            let inv_ry_v = f32x4::splat(simd, inv_ry);
            let zero = f32x4::splat(simd, 0.0);
            let one = f32x4::splat(simd, 1.0);
            let mut cached_y = usize::MAX;
            let mut cached_dx = 0.0_f32;
            // Linear trapezoid chord error over one row is `rx / (8 * ry^2 * (1 - u^2)^(3/2))`.
            // Keep error <= 0.012 px: `(1 - u^2)^3 >= (rx / (0.096 * ry^2))^2`.
            let trap_c = rx / (0.096 * ry * ry);
            let trap_c2 = trap_c * trap_c;
            for py in y_start..y_end {
                let row_off = (py - band_y0) * w;
                let pyf = py as f32;
                let dy0 = (pyf - cy) * inv_ry;
                let dy1 = (pyf + 1.0 - cy) * inv_ry;
                if dy0 * dy1 > 0.0 {
                    let rem0 = dy0.mul_add(-dy0, 1.0);
                    let rem1 = dy1.mul_add(-dy1, 1.0);
                    let rmin = rem0.min(rem1);
                    if rmin > 0.0 && rmin * rmin * rmin >= trap_c2 {
                        let dx0 = if cached_y == py {
                            cached_dx
                        } else {
                            rx * rem0.sqrt()
                        };
                        let dx1 = rx * rem1.sqrt();
                        cached_y = py + 1;
                        cached_dx = dx1;
                        let (dx_lo, dx_hi) = if dx0 < dx1 { (dx0, dx1) } else { (dx1, dx0) };
                        let l0 = cx - dx_hi;
                        let l1 = cx - dx_lo;
                        let r0 = cx + dx_lo;
                        let r1 = cx + dx_hi;
                        let lf0 = l0.floor();
                        let rf0 = r0.floor();
                        if l1 <= lf0 + 1.0 && r1 <= rf0 + 1.0 {
                            let pl = lf0 as i32;
                            let pr = rf0 as i32;
                            if pl == pr {
                                if pl >= clip_x0 as i32 && pl < clip_x1 as i32 {
                                    let cov = (dx_lo + dx_hi).min(1.0);
                                    if cov > 0.0 {
                                        dst[row_off + pl as usize].blend_one(
                                            simd, packed, &stored, stored_vec, sa, opaque, cov,
                                        );
                                    }
                                }
                            } else {
                                if pl >= clip_x0 as i32 && pl < clip_x1 as i32 {
                                    let cov =
                                        ((pl + 1) as f32 - f32::midpoint(l0, l1)).clamp(0.0, 1.0);
                                    if cov > 0.0 {
                                        dst[row_off + pl as usize].blend_one(
                                            simd, packed, &stored, stored_vec, sa, opaque, cov,
                                        );
                                    }
                                }
                                let in_lo =
                                    (pl + 1).max(clip_x0 as i32).min(clip_x1 as i32) as usize;
                                let in_hi = pr.max(in_lo as i32).min(clip_x1 as i32) as usize;
                                if in_lo < in_hi {
                                    P::fill_full_span(
                                        simd,
                                        &mut dst[row_off + in_lo..row_off + in_hi],
                                        packed,
                                        &stored,
                                        stored_vec,
                                        opaque,
                                        1.0 - sa,
                                        inv_a,
                                    );
                                }
                                if pr >= clip_x0 as i32 && pr < clip_x1 as i32 {
                                    let cov = (f32::midpoint(r0, r1) - pr as f32).clamp(0.0, 1.0);
                                    if cov > 0.0 {
                                        dst[row_off + pr as usize].blend_one(
                                            simd, packed, &stored, stored_vec, sa, opaque, cov,
                                        );
                                    }
                                }
                            }
                        } else {
                            let w_e = dx_hi - dx_lo;
                            let inv_w = if w_e > 1e-6 { 1.0 / w_e } else { 0.0 };
                            shade_trapezoid_span(
                                simd,
                                &mut dst[row_off..row_off + w],
                                clip_x0,
                                clip_x1,
                                l0,
                                l1,
                                w_e,
                                inv_w,
                                r0,
                                r1,
                                w_e,
                                inv_w,
                                packed,
                                &stored,
                                stored_vec,
                                sa,
                                opaque,
                                inv_a,
                            );
                        }
                        continue;
                    }
                }
                let ys = f32x4::splat(simd, pyf) + sub4;
                let dy = (ys - center_y) * inv_ry_v;
                let rad2 = (one - dy * dy).max(zero);
                let dx = rad_x * rad2.sqrt();
                shade_subrow4_span(
                    simd,
                    &mut dst[row_off..row_off + w],
                    center_x - dx,
                    center_x + dx,
                    clip_x0,
                    clip_x1,
                    packed,
                    &stored,
                    stored_vec,
                    sa,
                    opaque,
                    inv_a,
                );
            }
        },
    );
}

/// Analytically shades a solid-colour axis-aligned rounded rectangle
/// `rect = [x0, y0, x1, y1]` with circular corner radii `[tl, tr, br, bl]`
/// into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::suboptimal_flops,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize/i32 and f32; exact 1.0 enables direct stores and avoids libm fmaf on baseline x86_64"
)]
#[inline(never)]
fn shade_rounded_rect_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    rect: [f32; 4],
    radii: [f32; 4],
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(cr) = clip_rect {
        y_start = y_start.max(cr.y0.max(0) as usize);
        y_end = y_end.min(cr.y1.max(0) as usize);
        clip_x0 = clip_x0.max(cr.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(cr.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let [rx0, ry0, rx1, ry1] = rect;
    let [tl, tr, br, bl] = radii;
    let top_straight = ry0 + tl.max(tr);
    let bot_straight = ry1 - bl.max(br);
    // Clamped horizontal span for straight-body rows.
    let bx0 = rx0.max(clip_x0 as f32);
    let bx1 = rx1.min(clip_x1 as f32);
    if bx0 >= bx1 {
        return;
    }
    let sx_start = (bx0.floor() as usize).clamp(clip_x0, clip_x1);
    let sx_end = (bx1.ceil() as usize).clamp(sx_start, clip_x1);
    let single_col = sx_start + 1 == sx_end;
    let left_frac = if single_col {
        bx1 - bx0
    } else if bx0 > sx_start as f32 {
        (sx_start + 1) as f32 - bx0
    } else {
        0.0
    };
    let right_frac = if !single_col && bx1 < sx_end as f32 {
        bx1 - (sx_end - 1) as f32
    } else {
        0.0
    };
    let mid_x0 = if left_frac > 0.0 {
        sx_start + 1
    } else {
        sx_start
    };
    let mid_x1 = if right_frac > 0.0 { sx_end - 1 } else { sx_end };
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            let sub_off = [0.125_f32, 0.375, 0.625, 0.875];
            for py in y_start..y_end {
                let row_off = (py - band_y0) * w;
                let pyf = py as f32;
                // Straight body rows have exact rectangular spans — no corner sqrts.
                if pyf >= top_straight && pyf + 1.0 <= bot_straight {
                    if single_col {
                        dst[row_off + sx_start]
                            .blend_one(simd, packed, &stored, stored_vec, sa, opaque, left_frac);
                    } else {
                        if left_frac > 0.0 {
                            dst[row_off + sx_start].blend_one(
                                simd, packed, &stored, stored_vec, sa, opaque, left_frac,
                            );
                        }
                        if mid_x0 < mid_x1 {
                            P::fill_full_span(
                                simd,
                                &mut dst[row_off + mid_x0..row_off + mid_x1],
                                packed,
                                &stored,
                                stored_vec,
                                opaque,
                                1.0 - sa,
                                inv_a,
                            );
                        }
                        if right_frac > 0.0 {
                            dst[row_off + sx_end - 1].blend_one(
                                simd, packed, &stored, stored_vec, sa, opaque, right_frac,
                            );
                        }
                    }
                    continue;
                }
                let mut la = [0.0_f32; 4];
                let mut ra = [0.0_f32; 4];
                for k in 0..4 {
                    let y = pyf + sub_off[k];
                    if y <= ry0 || y >= ry1 {
                        continue;
                    }
                    let lx = if y < ry0 + tl {
                        let dy = (ry0 + tl) - y;
                        rx0 + tl - (tl * tl - dy * dy).max(0.0).sqrt()
                    } else if y > ry1 - bl {
                        let dy = y - (ry1 - bl);
                        rx0 + bl - (bl * bl - dy * dy).max(0.0).sqrt()
                    } else {
                        rx0
                    };
                    let rx = if y < ry0 + tr {
                        let dy = (ry0 + tr) - y;
                        rx1 - tr + (tr * tr - dy * dy).max(0.0).sqrt()
                    } else if y > ry1 - br {
                        let dy = y - (ry1 - br);
                        rx1 - br + (br * br - dy * dy).max(0.0).sqrt()
                    } else {
                        rx1
                    };
                    la[k] = lx;
                    ra[k] = rx;
                }
                // On the fractional top/bottom boundary rows (`pyf < ry0 || pyf + 1.0 > ry1`),
                // keep exact vertical coverage across the flat horizontal edge between corners
                // and run 4-subrow AA only over the narrow left/right corner spans.
                if pyf < ry0 || pyf + 1.0 > ry1 {
                    let row_cov = (pyf + 1.0).min(ry1) - pyf.max(ry0);
                    if row_cov <= 0.0 {
                        continue;
                    }
                    let (left_r, right_r) = if pyf < ry0 && pyf + 1.0 <= ry1 {
                        (tl, tr)
                    } else if pyf + 1.0 > ry1 && pyf >= ry0 {
                        (bl, br)
                    } else {
                        (tl.max(bl), tr.max(br))
                    };
                    let flat_lo = ((rx0 + left_r).ceil() as i32)
                        .clamp(clip_x0 as i32, clip_x1 as i32)
                        as usize;
                    let flat_hi = ((rx1 - right_r).floor() as i32)
                        .clamp(flat_lo as i32, clip_x1 as i32)
                        as usize;
                    let xl = f32x4::load_array(simd, la);
                    let xr = f32x4::load_array(simd, ra);
                    if clip_x0 < flat_lo {
                        shade_subrow4_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            xl,
                            xr,
                            clip_x0,
                            flat_lo,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                    }
                    if flat_lo < flat_hi {
                        P::composite_uniform(
                            simd,
                            &mut dst[row_off + flat_lo..row_off + flat_hi],
                            row_cov,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                    }
                    if flat_hi < clip_x1 {
                        shade_subrow4_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            xl,
                            xr,
                            flat_hi,
                            clip_x1,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                    }
                } else {
                    shade_subrow4_span(
                        simd,
                        &mut dst[row_off..row_off + w],
                        f32x4::load_array(simd, la),
                        f32x4::load_array(simd, ra),
                        clip_x0,
                        clip_x1,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                }
            }
        },
    );
}

/// Analytically shades a solid-colour undashed line stroke (oriented rect with
/// optional round caps) into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_capsule_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    ends: [f32; 4],
    geom: [f32; 8],
    radius: f32,
    round_caps: [bool; 2],
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        y_start = y_start.max(rect.y0.max(0) as usize);
        y_end = y_end.min(rect.y1.max(0) as usize);
        clip_x0 = clip_x0.max(rect.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let [x0, y0_e, x1, y1_e] = ends;
    let [
        nx,
        ny,
        s_long,
        s_cap,
        abs_s_long,
        inv_s_long,
        body_y0,
        body_y1,
    ] = geom;
    let dy = y1_e - y0_e;
    let corners = [
        (x0 + nx, y0_e + ny),
        (x0 - nx, y0_e - ny),
        (x1 - nx, y1_e - ny),
        (x1 + nx, y1_e + ny),
    ];
    let mut rect_edges = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 4];
    let mut n_edges = 0usize;
    if dy != 0.0 {
        rect_edges[n_edges] = (corners[0].1, corners[3].1, corners[0].0, s_long);
        rect_edges[n_edges + 1] = (corners[1].1, corners[2].1, corners[1].0, s_long);
        n_edges += 2;
    }
    if ny != 0.0 {
        if corners[0].1 < corners[1].1 {
            rect_edges[n_edges] = (corners[0].1, corners[1].1, corners[0].0, s_cap);
            rect_edges[n_edges + 1] = (corners[3].1, corners[2].1, corners[3].0, s_cap);
        } else {
            rect_edges[n_edges] = (corners[1].1, corners[0].1, corners[1].0, s_cap);
            rect_edges[n_edges + 1] = (corners[2].1, corners[3].1, corners[2].0, s_cap);
        }
        n_edges += 2;
    }
    let r2 = radius * radius;
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            let sub4 = f32x4::load_array(simd, [0.125, 0.375, 0.625, 0.875]);
            let inf_v = f32x4::splat(simd, f32::INFINITY);
            let neg_inf_v = f32x4::splat(simd, f32::NEG_INFINITY);
            let zero = f32x4::splat(simd, 0.0);
            let r2_v = f32x4::splat(simd, r2);
            let x0_v = f32x4::splat(simd, x0);
            let y0_v = f32x4::splat(simd, y0_e);
            let x1_v = f32x4::splat(simd, x1);
            let y1_v = f32x4::splat(simd, y1_e);
            if dy != 0.0 && (y_start as f32) >= body_y0 && (y_end as f32) <= body_y1 {
                let (ay0, _, ax0, s_long) = rect_edges[0];
                let (by0, _, bx0, _) = rect_edges[1];
                let mut t0 = (y_start as f32 - ay0).mul_add(s_long, ax0);
                let mut t1 = (y_start as f32 - by0).mul_add(s_long, bx0);
                let dx_w = (t1 - t0).abs();
                let mut lt = t0.min(t1);
                let _ = (&mut t0, &mut t1);
                for py in y_start..y_end {
                    let row_off = (py - band_y0) * w;
                    let lb = lt + s_long;
                    let (l0, l1) = if s_long >= 0.0 { (lt, lb) } else { (lb, lt) };
                    shade_trapezoid_span(
                        simd,
                        &mut dst[row_off..row_off + w],
                        clip_x0,
                        clip_x1,
                        l0,
                        l1,
                        abs_s_long,
                        inv_s_long,
                        l0 + dx_w,
                        l1 + dx_w,
                        abs_s_long,
                        inv_s_long,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                    lt = lb;
                }
                return;
            }
            for py in y_start..y_end {
                let row_off = (py - band_y0) * w;
                let pyf = py as f32;
                if pyf >= body_y0 && pyf + 1.0 <= body_y1 && dy != 0.0 {
                    // Inside the capsule body, the only active edges are the two
                    // parallel long edges `rect_edges[0]` and `rect_edges[1]`.
                    let (ay0, _, ax0, s_long) = rect_edges[0];
                    let (by0, _, bx0, _) = rect_edges[1];
                    let t0 = (pyf - ay0).mul_add(s_long, ax0);
                    let b0 = t0 + s_long;
                    let t1 = (pyf - by0).mul_add(s_long, bx0);
                    let b1 = t1 + s_long;
                    let (l0, l1, r0, r1) = if t0 < t1 {
                        (t0.min(b0), t0.max(b0), t1.min(b1), t1.max(b1))
                    } else {
                        (t1.min(b1), t1.max(b1), t0.min(b0), t0.max(b0))
                    };
                    shade_trapezoid_span(
                        simd,
                        &mut dst[row_off..row_off + w],
                        clip_x0,
                        clip_x1,
                        l0,
                        l1,
                        abs_s_long,
                        inv_s_long,
                        r0,
                        r1,
                        abs_s_long,
                        inv_s_long,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                    continue;
                }
                let ys = f32x4::splat(simd, pyf) + sub4;
                let mut xl = inf_v;
                let mut xr = neg_inf_v;
                for &(ey0, ey1, ex0, slope) in &rect_edges[..n_edges] {
                    let ey0_v = f32x4::splat(simd, ey0);
                    let ey1_v = f32x4::splat(simd, ey1);
                    let hit = ys.simd_ge(ey0_v) & ys.simd_lt(ey1_v);
                    let xh =
                        (ys - ey0_v).mul_add(f32x4::splat(simd, slope), f32x4::splat(simd, ex0));
                    xl = hit.select(xl.min(xh), xl);
                    xr = hit.select(xr.max(xh), xr);
                }
                if round_caps[0] {
                    let d = ys - y0_v;
                    let rem = r2_v - d * d;
                    let hit = rem.simd_gt(zero);
                    let hw = rem.max(zero).sqrt();
                    xl = hit.select(xl.min(x0_v - hw), xl);
                    xr = hit.select(xr.max(x0_v + hw), xr);
                }
                if round_caps[1] {
                    let d = ys - y1_v;
                    let rem = r2_v - d * d;
                    let hit = rem.simd_gt(zero);
                    let hw = rem.max(zero).sqrt();
                    xl = hit.select(xl.min(x1_v - hw), xl);
                    xr = hit.select(xr.max(x1_v + hw), xr);
                }
                shade_subrow4_span(
                    simd,
                    &mut dst[row_off..row_off + w],
                    xl,
                    xr,
                    clip_x0,
                    clip_x1,
                    packed,
                    &stored,
                    stored_vec,
                    sa,
                    opaque,
                    inv_a,
                );
            }
        },
    );
}

/// Analytically shades a solid-colour simple convex polygon (`3..=8` vertices)
/// into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_convex_poly_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    verts: &[[f32; 2]; 8],
    count: u8,
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        y_start = y_start.max(rect.y0.max(0) as usize);
        y_end = y_end.min(rect.y1.max(0) as usize);
        clip_x0 = clip_x0.max(rect.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let n = usize::from(count);
    let band_lo = y_start as f32;
    let band_hi = y_end as f32;
    let mut edges = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 8];
    let mut n_edges = 0usize;
    let mut band_verts = [0.0_f32; 8];
    let mut n_band_verts = 0usize;
    for i in 0..n {
        let [ax, ay] = verts[i];
        if ay > band_lo && ay < band_hi {
            band_verts[n_band_verts] = ay;
            n_band_verts += 1;
        }
        let [bx, by] = verts[(i + 1) % n];
        if ay < by {
            if by > band_lo && ay < band_hi {
                let slope = (bx - ax) / (by - ay);
                let abs_s = slope.abs();
                let inv_s = if abs_s > 1e-6 { 1.0 / abs_s } else { 0.0 };
                edges[n_edges] = (ay, by, ax, slope, abs_s, inv_s);
                n_edges += 1;
            }
        } else if by < ay && ay > band_lo && by < band_hi {
            let slope = (ax - bx) / (ay - by);
            let abs_s = slope.abs();
            let inv_s = if abs_s > 1e-6 { 1.0 / abs_s } else { 0.0 };
            edges[n_edges] = (by, ay, bx, slope, abs_s, inv_s);
            n_edges += 1;
        }
    }
    if n_edges < 2 {
        return;
    }
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            let sub4 = f32x4::load_array(simd, [0.125, 0.375, 0.625, 0.875]);
            let inf_v = f32x4::splat(simd, f32::INFINITY);
            let neg_inf_v = f32x4::splat(simd, f32::NEG_INFINITY);
            for py in y_start..y_end {
                let row_off = (py - band_y0) * w;
                let pyf = py as f32;
                let py1 = pyf + 1.0;
                let mut has_interior_vert = false;
                for &vy in &band_verts[..n_band_verts] {
                    if vy > pyf && vy < py1 {
                        has_interior_vert = true;
                        break;
                    }
                }
                if !has_interior_vert {
                    let y_mid = pyf + 0.5;
                    let mut left_e = None;
                    let mut right_e = None;
                    for &(ey0, ey1, ex0, slope, abs_s, inv_s) in &edges[..n_edges] {
                        if y_mid >= ey0 && y_mid < ey1 {
                            let xt = (pyf - ey0).mul_add(slope, ex0);
                            let xb = xt + slope;
                            let xm = f32::midpoint(xt, xb);
                            let (lo, hi) = if slope >= 0.0 { (xt, xb) } else { (xb, xt) };
                            match left_e {
                                None => left_e = Some((xm, lo, hi, abs_s, inv_s)),
                                Some((lm, l0, l1, lw, l_inv_w)) => {
                                    if xm < lm {
                                        right_e = Some((l0, l1, lw, l_inv_w));
                                        left_e = Some((xm, lo, hi, abs_s, inv_s));
                                    } else {
                                        right_e = Some((lo, hi, abs_s, inv_s));
                                    }
                                }
                            }
                        }
                    }
                    if let (Some((_, l0, l1, lw, l_inv_w)), Some((r0, r1, rw, r_inv_w))) =
                        (left_e, right_e)
                    {
                        shade_trapezoid_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            clip_x0,
                            clip_x1,
                            l0,
                            l1,
                            lw,
                            l_inv_w,
                            r0,
                            r1,
                            rw,
                            r_inv_w,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                    }
                    continue;
                }
                let ys = f32x4::splat(simd, pyf) + sub4;
                let mut xl = inf_v;
                let mut xr = neg_inf_v;
                for &(ey0, ey1, ex0, slope, _, _) in &edges[..n_edges] {
                    let ey0_v = f32x4::splat(simd, ey0);
                    let ey1_v = f32x4::splat(simd, ey1);
                    let hit = ys.simd_ge(ey0_v) & ys.simd_lt(ey1_v);
                    let xh =
                        (ys - ey0_v).mul_add(f32x4::splat(simd, slope), f32x4::splat(simd, ex0));
                    xl = hit.select(xl.min(xh), xl);
                    xr = hit.select(xr.max(xh), xr);
                }
                shade_subrow4_span(
                    simd,
                    &mut dst[row_off..row_off + w],
                    xl,
                    xr,
                    clip_x0,
                    clip_x1,
                    packed,
                    &stored,
                    stored_vec,
                    sa,
                    opaque,
                    inv_a,
                );
            }
        },
    );
}

/// Analytically shades a solid-colour undashed open polyline stroke (`3..=8`
/// vertices) into `dst` (either `[f32; 4]` or direct `[half::f16; 4]`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::many_single_char_names,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize/i32 and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_polyline_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    verts: &[[f32; 2]; 8],
    count: u8,
    radius: f32,
    caps: [u8; 2],
    join: u8,
    miter_limit: f32,
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    #[derive(Clone, Copy)]
    struct Piece {
        body_y0: f32,
        body_y1: f32,
        abs_s_long: f32,
        inv_s_long: f32,
        dx_w: f32,
        n_edges: u8,
        edges: [(f32, f32, f32, f32); 4],
    }
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        y_start = y_start.max(rect.y0.max(0) as usize);
        y_end = y_end.min(rect.y1.max(0) as usize);
        clip_x0 = clip_x0.max(rect.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let n = usize::from(count);
    let m = n - 1;
    let band_lo = y_start as f32;
    let band_hi = y_end as f32;
    let join_pad = if join == 0 {
        radius * miter_limit.clamp(1.5, 16.0)
    } else {
        radius * 1.5
    };

    let mut need_seg = [false; 7];
    let mut seg_in_band = [false; 7];
    let mut any_in_band = false;
    let seg_pad = if caps[0] == 1 || caps[1] == 1 {
        radius * std::f32::consts::SQRT_2
    } else {
        radius
    };
    for i in 0..m {
        let ay = verts[i][1];
        let by = verts[i + 1][1];
        if ay.max(by) + seg_pad > band_lo && ay.min(by) - seg_pad < band_hi {
            seg_in_band[i] = true;
            need_seg[i] = true;
            any_in_band = true;
        }
    }
    for i in 1..m {
        let py = verts[i][1];
        if py + join_pad > band_lo && py - join_pad < band_hi {
            need_seg[i - 1] = true;
            need_seg[i] = true;
            any_in_band = true;
        }
    }
    if !any_in_band {
        return;
    }

    let mut seg_t = [(0.0_f32, 0.0_f32); 7];
    let mut seg_n = [(0.0_f32, 0.0_f32); 7];
    let mut seg_slopes = [(0.0_f32, 0.0_f32); 7];
    for i in 0..m {
        if !need_seg[i] {
            continue;
        }
        let dx = verts[i + 1][0] - verts[i][0];
        let dy = verts[i + 1][1] - verts[i][1];
        let len_sq = dx.mul_add(dx, dy * dy);
        let inv = if len_sq > 1e-12 {
            1.0 / len_sq.sqrt()
        } else {
            0.0
        };
        let tx = dx * inv;
        let ty = dy * inv;
        seg_t[i] = (tx, ty);
        seg_n[i] = (-ty * radius, tx * radius);
        let s_long = if dy == 0.0 { 0.0 } else { dx / dy };
        let s_cap = if dx == 0.0 { 0.0 } else { -dy / dx };
        seg_slopes[i] = (s_long, s_cap);
    }

    let mut pieces = [const { MaybeUninit::<Piece>::uninit() }; 13];
    let mut piece_y = [(0.0_f32, 0.0_f32); 13];
    let mut n_pieces = 0usize;
    let push_quad_slopes = |pieces: &mut [MaybeUninit<Piece>; 13],
                            piece_y: &mut [(f32, f32); 13],
                            n_pieces: &mut usize,
                            pts: [(f32, f32); 4],
                            slopes: [f32; 4],
                            body_range: (f32, f32)| {
        let y_lo = pts[0].1.min(pts[1].1).min(pts[2].1).min(pts[3].1);
        let y_hi = pts[0].1.max(pts[1].1).max(pts[2].1).max(pts[3].1);
        if y_hi <= band_lo || y_lo >= band_hi {
            return;
        }
        let mut edges = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 4];
        let mut ne = 0usize;
        for i in 0..4 {
            let (ax, ay) = pts[i];
            let (bx, by) = pts[(i + 1) & 3];
            if ay < by {
                edges[ne] = (ay, by, ax, slopes[i]);
                ne += 1;
            } else if by < ay {
                edges[ne] = (by, ay, bx, slopes[i]);
                ne += 1;
            }
        }
        if ne >= 2 {
            piece_y[*n_pieces] = (y_lo, y_hi);
            pieces[*n_pieces].write(Piece {
                body_y0: body_range.0,
                body_y1: body_range.1,
                abs_s_long: 0.0,
                inv_s_long: 0.0,
                dx_w: 0.0,
                n_edges: ne as u8,
                edges,
            });
            *n_pieces += 1;
        }
    };
    let push_bevel = |pieces: &mut [MaybeUninit<Piece>; 13],
                      piece_y: &mut [(f32, f32); 13],
                      n_pieces: &mut usize,
                      p0: (f32, f32),
                      p1: (f32, f32),
                      p2: (f32, f32),
                      s_cap_a: f32,
                      s_cap_b: f32| {
        let y_lo = p0.1.min(p1.1).min(p2.1);
        let y_hi = p0.1.max(p1.1).max(p2.1);
        if y_hi <= band_lo || y_lo >= band_hi {
            return;
        }
        let mut edges = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 4];
        let mut ne = 0usize;
        if p0.1 < p1.1 {
            edges[ne] = (p0.1, p1.1, p0.0, s_cap_a);
            ne += 1;
        } else if p1.1 < p0.1 {
            edges[ne] = (p1.1, p0.1, p1.0, s_cap_a);
            ne += 1;
        }
        if p1.1 < p2.1 {
            edges[ne] = (p1.1, p2.1, p1.0, (p2.0 - p1.0) / (p2.1 - p1.1));
            ne += 1;
        } else if p2.1 < p1.1 {
            edges[ne] = (p2.1, p1.1, p2.0, (p1.0 - p2.0) / (p1.1 - p2.1));
            ne += 1;
        }
        if p2.1 < p0.1 {
            edges[ne] = (p2.1, p0.1, p2.0, s_cap_b);
            ne += 1;
        } else if p0.1 < p2.1 {
            edges[ne] = (p0.1, p2.1, p0.0, s_cap_b);
            ne += 1;
        }
        if ne >= 2 {
            piece_y[*n_pieces] = (y_lo, y_hi);
            pieces[*n_pieces].write(Piece {
                body_y0: f32::INFINITY,
                body_y1: f32::NEG_INFINITY,
                abs_s_long: 0.0,
                inv_s_long: 0.0,
                dx_w: 0.0,
                n_edges: ne as u8,
                edges,
            });
            *n_pieces += 1;
        }
    };

    let mut discs = [(0.0_f32, 0.0_f32); 8];
    let mut n_discs = 0usize;
    if caps[0] == 2 && verts[0][1] + radius > band_lo && verts[0][1] - radius < band_hi {
        discs[n_discs] = verts[0].into();
        n_discs += 1;
    }
    if caps[1] == 2 && verts[m][1] + radius > band_lo && verts[m][1] - radius < band_hi {
        discs[n_discs] = verts[m].into();
        n_discs += 1;
    }

    let miter_thresh = if miter_limit > 0.0 {
        2.0 / (miter_limit * miter_limit)
    } else {
        f32::INFINITY
    };
    for i in 0..m {
        if seg_in_band[i] {
            let (tx, ty) = seg_t[i];
            let (nx, ny) = seg_n[i];
            let (s_long, s_cap) = seg_slopes[i];
            let mut ax = verts[i][0];
            let mut ay = verts[i][1];
            let mut bx = verts[i + 1][0];
            let mut by = verts[i + 1][1];
            if i == 0 && caps[0] == 1 {
                ax = f32::mul_add(tx, -radius, ax);
                ay = f32::mul_add(ty, -radius, ay);
            }
            if i + 1 == m && caps[1] == 1 {
                bx = f32::mul_add(tx, radius, bx);
                by = f32::mul_add(ty, radius, by);
            }
            let (c0, c1, c2, c3, left_first) = if ay <= by {
                (
                    (ax + nx, ay + ny),
                    (ax - nx, ay - ny),
                    (bx - nx, by - ny),
                    (bx + nx, by + ny),
                    true,
                )
            } else {
                (
                    (bx + nx, by + ny),
                    (bx - nx, by - ny),
                    (ax - nx, ay - ny),
                    (ax + nx, ay + ny),
                    false,
                )
            };
            let y_lo = c0.1.min(c1.1).min(c2.1).min(c3.1);
            let y_hi = c0.1.max(c1.1).max(c2.1).max(c3.1);
            if y_hi > band_lo && y_lo < band_hi {
                let mut edges = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 4];
                let mut ne = 0usize;
                let mut body_y0 = f32::INFINITY;
                let mut body_y1 = f32::NEG_INFINITY;
                let mut abs_s_long = 0.0_f32;
                let mut inv_s_long = 0.0_f32;
                let mut dx_w = 0.0_f32;
                if c0.1 < c3.1 {
                    // Place left long edge at `edges[0]` and right long edge at `edges[1]`.
                    if left_first {
                        edges[0] = (c0.1, c3.1, c0.0, s_long);
                        edges[1] = (c1.1, c2.1, c1.0, s_long);
                    } else {
                        edges[0] = (c1.1, c2.1, c1.0, s_long);
                        edges[1] = (c0.1, c3.1, c0.0, s_long);
                    }
                    body_y0 = edges[0].0.max(edges[1].0);
                    body_y1 = edges[0].1.min(edges[1].1);
                    abs_s_long = s_long.abs();
                    inv_s_long = if abs_s_long > 1e-6 {
                        1.0 / abs_s_long
                    } else {
                        0.0
                    };
                    dx_w = (edges[0].0 - edges[1].0).mul_add(s_long, edges[1].2 - edges[0].2);
                    ne = 2;
                }
                if c0.1 < c1.1 {
                    edges[ne] = (c0.1, c1.1, c0.0, s_cap);
                    edges[ne + 1] = (c3.1, c2.1, c3.0, s_cap);
                    ne += 2;
                } else if c1.1 < c0.1 {
                    edges[ne] = (c1.1, c0.1, c1.0, s_cap);
                    edges[ne + 1] = (c2.1, c3.1, c2.0, s_cap);
                    ne += 2;
                }
                if ne >= 2 {
                    piece_y[n_pieces] = (y_lo, y_hi);
                    pieces[n_pieces].write(Piece {
                        body_y0,
                        body_y1,
                        abs_s_long,
                        inv_s_long,
                        dx_w,
                        n_edges: ne as u8,
                        edges,
                    });
                    n_pieces += 1;
                }
            }
        }
        let jv = i + 1;
        if jv < m {
            let [px, py] = verts[jv];
            if py + join_pad <= band_lo || py - join_pad >= band_hi {
                continue;
            }
            if join == 2 {
                if py + radius > band_lo && py - radius < band_hi {
                    discs[n_discs] = (px, py);
                    n_discs += 1;
                }
                continue;
            }
            let (ux, uy) = seg_t[jv - 1];
            let (vx, vy) = seg_t[jv];
            let cross = f32::mul_add(uy, -vx, ux * vy);
            if cross.abs() <= 1e-6 {
                continue;
            }
            let (nax, nay) = seg_n[jv - 1];
            let (nbx, nby) = seg_n[jv];
            let (s_long_a, s_cap_a) = seg_slopes[jv - 1];
            let (s_long_b, s_cap_b) = seg_slopes[jv];
            let s = if cross < 0.0 { 1.0_f32 } else { -1.0_f32 };
            let pa = (f32::mul_add(s, nax, px), f32::mul_add(s, nay, py));
            let pb = (f32::mul_add(s, nbx, px), f32::mul_add(s, nby, py));
            let dot = f32::mul_add(uy, vy, ux * vx);
            let denom = 1.0 + dot;
            if cross.abs() * radius <= 0.03 * denom {
                continue;
            }
            if join == 0 && denom >= miter_thresh && denom > 1e-6 {
                let inv = s / denom;
                let apex = (
                    f32::mul_add(nax + nbx, inv, px),
                    f32::mul_add(nay + nby, inv, py),
                );
                push_quad_slopes(
                    &mut pieces,
                    &mut piece_y,
                    &mut n_pieces,
                    [(px, py), pa, apex, pb],
                    [s_cap_a, s_long_a, s_long_b, s_cap_b],
                    (f32::INFINITY, f32::NEG_INFINITY),
                );
            } else {
                push_bevel(
                    &mut pieces,
                    &mut piece_y,
                    &mut n_pieces,
                    (px, py),
                    pa,
                    pb,
                    s_cap_a,
                    s_cap_b,
                );
            }
        }
    }
    if n_pieces == 0 && n_discs == 0 {
        return;
    }
    // SAFETY: `pieces[..n_pieces]` were all initialized via `.write(...)` above.
    let active_pieces: &[Piece] =
        unsafe { std::slice::from_raw_parts(pieces.as_ptr().cast::<Piece>(), n_pieces) };
    let active_piece_y = &piece_y[..n_pieces];
    let active_discs = &discs[..n_discs];

    let r2 = radius * radius;
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            if n_discs == 0 && n_pieces == 1 {
                let pc = &active_pieces[0];
                if band_lo >= pc.body_y0 && band_hi <= pc.body_y1 {
                    let (ey0, _, ex0, slope) = pc.edges[0];
                    let dx_w = pc.dx_w;
                    let abs_s = pc.abs_s_long;
                    let inv_s = pc.inv_s_long;
                    let mut xt = (y_start as f32 - ey0).mul_add(slope, ex0);
                    for py in y_start..y_end {
                        let row_off = (py - band_y0) * w;
                        let xb = xt + slope;
                        let (l0, l1) = if slope >= 0.0 { (xt, xb) } else { (xb, xt) };
                        shade_trapezoid_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            clip_x0,
                            clip_x1,
                            l0,
                            l1,
                            abs_s,
                            inv_s,
                            l0 + dx_w,
                            l1 + dx_w,
                            abs_s,
                            inv_s,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                        xt = xb;
                    }
                    return;
                }
            }
            let sub4 = f32x4::load_array(simd, [0.125, 0.375, 0.625, 0.875]);
            let inf_v = f32x4::splat(simd, f32::INFINITY);
            let neg_inf_v = f32x4::splat(simd, f32::NEG_INFINITY);
            let zero = f32x4::splat(simd, 0.0);
            let r2_v = f32x4::splat(simd, r2);
            let mut piece_a = [const { MaybeUninit::<[f32; 4]>::uninit() }; 21];
            let mut piece_b = [const { MaybeUninit::<[f32; 4]>::uninit() }; 21];
            let mut spans = [[const { MaybeUninit::<(f32, f32)>::uninit() }; 21]; 4];
            let mut raw = [const { MaybeUninit::<(f32, f32)>::uninit() }; 21];
            let mut pranges = [const { MaybeUninit::<(usize, usize)>::uninit() }; 32];
            let mut merged = [const { MaybeUninit::<(usize, usize)>::uninit() }; 32];

            for py in y_start..y_end {
                let row_off = (py - band_y0) * w;
                let pyf = py as f32;
                let py1 = pyf + 1.0;

                let mut has_disc = false;
                for &(_, dy) in active_discs {
                    if dy + radius > pyf && dy - radius < py1 {
                        has_disc = true;
                        break;
                    }
                }
                let mut row_pieces = [0u8; 13];
                let mut nrp = 0usize;
                let mut all_body = !has_disc;
                for (idx, &(y_lo, y_hi)) in active_piece_y.iter().enumerate() {
                    if y_hi > pyf && y_lo < py1 {
                        row_pieces[nrp] = idx as u8;
                        nrp += 1;
                        if all_body {
                            let pc = &active_pieces[idx];
                            if pyf < pc.body_y0 || py1 > pc.body_y1 {
                                all_body = false;
                            }
                        }
                    }
                }
                if nrp == 0 && !has_disc {
                    continue;
                }

                if all_body && (1..=4).contains(&nrp) {
                    let mut legs = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 4];
                    for (slot, &pidx) in row_pieces[..nrp].iter().enumerate() {
                        let pc = &active_pieces[usize::from(pidx)];
                        let (ey0, _, ex0, slope) = pc.edges[0];
                        let xt = (pyf - ey0).mul_add(slope, ex0);
                        let xb = xt + slope;
                        let (l0, l1) = if slope >= 0.0 { (xt, xb) } else { (xb, xt) };
                        let r0 = l0 + pc.dx_w;
                        let r1 = l1 + pc.dx_w;
                        legs[slot] = (l0, l1, r0, r1, pc.abs_s_long, pc.inv_s_long);
                    }
                    let mut ok = true;
                    if nrp > 1 {
                        for i in 1..nrp {
                            let key = legs[i];
                            let mut j = i;
                            while j > 0 && legs[j - 1].0 > key.0 {
                                legs[j] = legs[j - 1];
                                j -= 1;
                            }
                            legs[j] = key;
                        }
                        for i in 1..nrp {
                            if legs[i - 1].3.ceil() > legs[i].0.floor() {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        let row = &mut dst[row_off..row_off + w];
                        for &(l0, l1, r0, r1, lw, l_inv_w) in &legs[..nrp] {
                            shade_trapezoid_span(
                                simd, row, clip_x0, clip_x1, l0, l1, lw, l_inv_w, r0, r1, lw,
                                l_inv_w, packed, &stored, stored_vec, sa, opaque, inv_a,
                            );
                        }
                        continue;
                    }
                }

                let ys = f32x4::splat(simd, pyf) + sub4;
                let mut np = 0usize;
                let mut u_a = inf_v;
                let mut u_b = neg_inf_v;
                let mut all_connected = true;
                for &pidx in &row_pieces[..nrp] {
                    let pc = &active_pieces[usize::from(pidx)];
                    let (pa, pb) = if pyf >= pc.body_y0 && py1 <= pc.body_y1 {
                        let (ey0, _, ex0, slope) = pc.edges[0];
                        let pa = (ys - f32x4::splat(simd, ey0))
                            .mul_add(f32x4::splat(simd, slope), f32x4::splat(simd, ex0));
                        (pa, pa + f32x4::splat(simd, pc.dx_w))
                    } else {
                        let mut pa = inf_v;
                        let mut pb = neg_inf_v;
                        for &(ey0, ey1, ex0, slope) in &pc.edges[..usize::from(pc.n_edges)] {
                            let ey0_v = f32x4::splat(simd, ey0);
                            let ey1_v = f32x4::splat(simd, ey1);
                            let hit = ys.simd_ge(ey0_v) & ys.simd_lt(ey1_v);
                            let xh = (ys - ey0_v)
                                .mul_add(f32x4::splat(simd, slope), f32x4::splat(simd, ex0));
                            pa = hit.select(pa.min(xh), pa);
                            pb = hit.select(pb.max(xh), pb);
                        }
                        (pa, pb)
                    };
                    if np == 0 {
                        u_a = pa;
                        u_b = pb;
                    } else if all_connected {
                        let ok =
                            u_a.simd_ge(u_b) | pa.simd_ge(pb) | (pa.simd_le(u_b) & u_a.simd_le(pb));
                        let m: [i32; 4] = ok.into();
                        if (m[0] & m[1] & m[2] & m[3]) != 0 {
                            u_a = u_a.min(pa);
                            u_b = u_b.max(pb);
                        } else {
                            all_connected = false;
                        }
                    }
                    piece_a[np].write(pa.to_array());
                    piece_b[np].write(pb.to_array());
                    np += 1;
                }
                if has_disc {
                    for &(dx, dy) in active_discs {
                        if dy + radius <= pyf || dy - radius >= py1 {
                            continue;
                        }
                        let d = ys - f32x4::splat(simd, dy);
                        let rem = r2_v - d * d;
                        let hit = rem.simd_gt(zero);
                        let hw = rem.max(zero).sqrt();
                        let dx_v = f32x4::splat(simd, dx);
                        let pa = hit.select(dx_v - hw, inf_v);
                        let pb = hit.select(dx_v + hw, neg_inf_v);
                        if np == 0 {
                            u_a = pa;
                            u_b = pb;
                        } else if all_connected {
                            let ok = u_a.simd_ge(u_b)
                                | pa.simd_ge(pb)
                                | (pa.simd_le(u_b) & u_a.simd_le(pb));
                            let m: [i32; 4] = ok.into();
                            if (m[0] & m[1] & m[2] & m[3]) != 0 {
                                u_a = u_a.min(pa);
                                u_b = u_b.max(pb);
                            } else {
                                all_connected = false;
                            }
                        }
                        piece_a[np].write(pa.to_array());
                        piece_b[np].write(pb.to_array());
                        np += 1;
                    }
                }
                if np == 0 {
                    continue;
                }
                if all_connected {
                    shade_subrow4_span(
                        simd,
                        &mut dst[row_off..row_off + w],
                        u_a,
                        u_b,
                        clip_x0,
                        clip_x1,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                    continue;
                }

                // SAFETY: `piece_a[0..np]` and `piece_b[0..np]` were written
                // in lockstep in the piece and disc loops above.
                let left_spans =
                    unsafe { std::slice::from_raw_parts(piece_a.as_ptr().cast::<[f32; 4]>(), np) };
                // SAFETY: Same initialization guarantee as `left_spans`.
                let right_spans =
                    unsafe { std::slice::from_raw_parts(piece_b.as_ptr().cast::<[f32; 4]>(), np) };
                let mut n_spans = [0usize; 4];
                let mut max_spans = 0usize;
                let mut total_spans = 0usize;
                for k in 0..4 {
                    let mut nr = 0usize;
                    for idx in 0..np {
                        let a = left_spans[idx][k];
                        let b = right_spans[idx][k];
                        if a < b {
                            raw[nr].write((a, b));
                            nr += 1;
                        }
                    }
                    if nr == 0 {
                        continue;
                    }
                    // SAFETY: `raw[0..nr]` were initialized in the loop above.
                    let raw_s = unsafe {
                        std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<(f32, f32)>(), nr)
                    };
                    if nr == 1 {
                        spans[k][0].write(raw_s[0]);
                        n_spans[k] = 1;
                    } else {
                        for i in 1..nr {
                            let key = raw_s[i];
                            let mut j = i;
                            while j > 0 && raw_s[j - 1].0 > key.0 {
                                raw_s[j] = raw_s[j - 1];
                                j -= 1;
                            }
                            raw_s[j] = key;
                        }
                        let mut cur = raw_s[0];
                        let mut out_n = 0usize;
                        for &(a, b) in &raw_s[1..nr] {
                            if a <= cur.1 {
                                cur.1 = cur.1.max(b);
                            } else {
                                spans[k][out_n].write(cur);
                                out_n += 1;
                                cur = (a, b);
                            }
                        }
                        spans[k][out_n].write(cur);
                        out_n += 1;
                        n_spans[k] = out_n;
                    }
                    max_spans = max_spans.max(n_spans[k]);
                    total_spans += n_spans[k];
                }
                if total_spans == 0 {
                    continue;
                }
                if max_spans == 1 {
                    let mut la = [f32::INFINITY; 4];
                    let mut ra = [f32::NEG_INFINITY; 4];
                    for k in 0..4 {
                        if n_spans[k] == 1 {
                            // SAFETY: `n_spans[k] == 1`, so `spans[k][0]` was written above.
                            let (a, b) = unsafe { spans[k][0].assume_init() };
                            la[k] = a;
                            ra[k] = b;
                        }
                    }
                    shade_subrow4_span(
                        simd,
                        &mut dst[row_off..row_off + w],
                        f32x4::load_array(simd, la),
                        f32x4::load_array(simd, ra),
                        clip_x0,
                        clip_x1,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                    continue;
                }
                if max_spans == 2 {
                    let mut l0 = [f32::INFINITY; 4];
                    let mut r0 = [f32::NEG_INFINITY; 4];
                    let mut l1 = [f32::INFINITY; 4];
                    let mut r1 = [f32::NEG_INFINITY; 4];
                    let mut max_r0 = f32::NEG_INFINITY;
                    let mut min_l1 = f32::INFINITY;
                    let mut two_legs = true;
                    for k in 0..4 {
                        if n_spans[k] == 2 {
                            // SAFETY: `n_spans[k] == 2`, so `spans[k][0..2]` were written above.
                            let (a0, b0) = unsafe { spans[k][0].assume_init() };
                            // SAFETY: `n_spans[k] == 2`, so `spans[k][1]` was written above.
                            let (a1, b1) = unsafe { spans[k][1].assume_init() };
                            l0[k] = a0;
                            r0[k] = b0;
                            l1[k] = a1;
                            r1[k] = b1;
                            max_r0 = max_r0.max(b0);
                            min_l1 = min_l1.min(a1);
                        } else if n_spans[k] == 1 {
                            two_legs = false;
                            break;
                        }
                    }
                    if two_legs && max_r0.ceil() <= min_l1.floor() {
                        shade_subrow4_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            f32x4::load_array(simd, l0),
                            f32x4::load_array(simd, r0),
                            clip_x0,
                            clip_x1,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                        shade_subrow4_span(
                            simd,
                            &mut dst[row_off..row_off + w],
                            f32x4::load_array(simd, l1),
                            f32x4::load_array(simd, r1),
                            clip_x0,
                            clip_x1,
                            packed,
                            &stored,
                            stored_vec,
                            sa,
                            opaque,
                            inv_a,
                        );
                        continue;
                    }
                }
                let mut npr = 0usize;
                for k in 0..4 {
                    // SAFETY: `spans[k][0..n_spans[k]]` were initialized above.
                    let sk = unsafe {
                        std::slice::from_raw_parts(
                            spans[k].as_ptr().cast::<(f32, f32)>(),
                            n_spans[k],
                        )
                    };
                    for &(a, b) in sk {
                        let lo = (a.floor() as i32).clamp(clip_x0 as i32, clip_x1 as i32) as usize;
                        let hi = (b.ceil() as i32).clamp(lo as i32, clip_x1 as i32) as usize;
                        if lo < hi && npr < 32 {
                            pranges[npr].write((lo, hi));
                            npr += 1;
                        }
                    }
                }
                if npr == 0 {
                    continue;
                }
                // SAFETY: `pranges[0..npr]` were initialized in the loop above.
                let pr = unsafe {
                    std::slice::from_raw_parts_mut(
                        pranges.as_mut_ptr().cast::<(usize, usize)>(),
                        npr,
                    )
                };
                for i in 1..npr {
                    let key = pr[i];
                    let mut j = i;
                    while j > 0 && pr[j - 1].0 > key.0 {
                        pr[j] = pr[j - 1];
                        j -= 1;
                    }
                    pr[j] = key;
                }
                let mut nm = 0usize;
                let mut cur = pr[0];
                for &(lo, hi) in &pr[1..npr] {
                    if lo <= cur.1 {
                        cur.1 = cur.1.max(hi);
                    } else {
                        merged[nm].write(cur);
                        nm += 1;
                        cur = (lo, hi);
                    }
                }
                merged[nm].write(cur);
                nm += 1;
                // SAFETY: `merged[0..nm]` were initialized in the merge loop above.
                let mg = unsafe {
                    std::slice::from_raw_parts(merged.as_ptr().cast::<(usize, usize)>(), nm)
                };
                // SAFETY: `spans[k][0..n_spans[k]]` were initialized in the loop above.
                let sks: [&[(f32, f32)]; 4] = std::array::from_fn(|k| unsafe {
                    std::slice::from_raw_parts(spans[k].as_ptr().cast::<(f32, f32)>(), n_spans[k])
                });
                let mut cur_idx = [0usize; 4];
                let row = &mut dst[row_off..row_off + w];
                for &(lo, hi) in mg {
                    let mut px = lo;
                    while px < hi {
                        let pxf = px as f32;
                        let px1 = pxf + 1.0;
                        let mut full_end = f32::INFINITY;
                        let mut all_full = true;
                        for k in 0..4 {
                            let sk = sks[k];
                            let mut ci = cur_idx[k];
                            while ci < sk.len() && sk[ci].1 <= pxf {
                                ci += 1;
                            }
                            cur_idx[k] = ci;
                            if ci < sk.len() && sk[ci].0 <= pxf && sk[ci].1 >= px1 {
                                full_end = full_end.min(sk[ci].1);
                            } else {
                                all_full = false;
                            }
                        }
                        if all_full {
                            let in_hi = (full_end.floor() as usize).clamp(px + 1, hi);
                            P::fill_full_span(
                                simd,
                                &mut row[px..in_hi],
                                packed,
                                &stored,
                                stored_vec,
                                opaque,
                                1.0 - sa,
                                inv_a,
                            );
                            px = in_hi;
                            continue;
                        }
                        let mut sum = 0.0_f32;
                        for k in 0..4 {
                            for &(a, b) in &sks[k][cur_idx[k]..] {
                                if a >= px1 {
                                    break;
                                }
                                let hi_x = px1.min(b);
                                let lo_x = pxf.max(a);
                                sum += hi_x - lo_x;
                            }
                        }
                        let cov = if sum < 4.0 { sum * 0.25 } else { 1.0 };
                        if cov > 0.0 {
                            row[px].blend_one(simd, packed, &stored, stored_vec, sa, opaque, cov);
                        }
                        px += 1;
                    }
                }
            }
        },
    );
}

#[expect(
    clippy::inline_always,
    reason = "hot per-piece span union inside dispatched SIMD loop"
)]
#[inline(always)]
fn push_span(raw: &mut [Vec<(f32, f32)>; 4], sorted: &mut [bool; 4], la: [f32; 4], ra: [f32; 4]) {
    for k in 0..4 {
        let a = la[k];
        let b = ra[k];
        if a < b {
            let rk = &mut raw[k];
            let len = rk.len();
            if len > 0 {
                let prev_a = if len >= 2 {
                    rk[len - 2].0
                } else {
                    f32::NEG_INFINITY
                };
                let last = &mut rk[len - 1];
                if a <= last.1 && b >= last.0 {
                    if a < last.0 {
                        last.0 = a;
                        if a < prev_a {
                            sorted[k] = false;
                        }
                    }
                    if b > last.1 {
                        last.1 = b;
                    }
                    continue;
                }
                if a < last.0 {
                    sorted[k] = false;
                }
            }
            rk.push((a, b));
        }
    }
}

/// Analytically shades a pre-bucketed arbitrary-length solid open polyline
/// stroke (`>= 9` vertices) into `dst` (either `[f32; 4]` or direct
/// `[half::f16; 4]`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "clamped surface pixel indices fit usize/i32 and f32; exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_long_polyline_solid<S: Simd, P: PixelTarget>(
    simd: S,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    buffers: &mut Buffers,
    data: &crate::render::lower::LongPolyline,
    offset: [f32; 2],
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut y_start = usize::from(bbox.y0).max(band_y0);
    let mut y_end = usize::from(bbox.y1).min(band_y0 + bh);
    let mut clip_x0 = usize::from(bbox.x0).min(w);
    let mut clip_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        y_start = y_start.max(rect.y0.max(0) as usize);
        y_end = y_end.min(rect.y1.max(0) as usize);
        clip_x0 = clip_x0.max(rect.x0.max(0) as usize).min(w);
        clip_x1 = clip_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if y_start >= y_end || clip_x0 >= clip_x1 {
        return;
    }
    let n_bands = data.band_off.len().saturating_sub(1);
    if n_bands == 0 {
        return;
    }
    let bucket_shift = crate::render::lower::LONG_POLY_BUCKET_H.trailing_zeros();
    let bucket_h = crate::render::lower::LONG_POLY_BUCKET_H as i32;
    let b_base = data.band_base;
    let b_end = b_base + n_bands as i32;
    let [ox, oy] = offset;
    let piece_y = &data.piece_y;
    let pieces = &data.pieces;
    let discs = &data.discs;
    let n_pieces = pieces.len();
    let radius = data.radius;
    let r2 = radius * radius;
    let span_w = clip_x1 - clip_x0;
    if buffers.poly_cov.len() < span_w {
        buffers.poly_cov.resize(span_w, 0.0);
    }
    let raw = &mut buffers.poly_raw;
    let cov_buf = &mut buffers.poly_cov[..span_w];
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let sub4 = f32x4::load_array(simd, [0.125, 0.375, 0.625, 0.875]);
            let inf_v = f32x4::splat(simd, f32::INFINITY);
            let neg_inf_v = f32x4::splat(simd, f32::NEG_INFINITY);
            let zero = f32x4::splat(simd, 0.0);
            let r2_v = f32x4::splat(simd, r2);
            let clip_lo_f = clip_x0 as f32;
            let clip_hi_f = clip_x1 as f32;
            for py in y_start..y_end {
                let ly = py as f32 - oy;
                let ly1 = ly + 1.0;
                let b0 = (ly.floor() as i32) >> bucket_shift;
                let b1 = ((ly1.ceil() as i32) - 1) >> bucket_shift;
                let in0 = b0 >= b_base && b0 < b_end;
                let in1 = b1 != b0 && b1 >= b_base && b1 < b_end;
                if !in0 && !in1 {
                    continue;
                }
                let ids0: &[u32] = if in0 {
                    let rel = (b0 - b_base) as usize;
                    &data.band_ids[data.band_off[rel] as usize..data.band_off[rel + 1] as usize]
                } else {
                    &[]
                };
                let ids1: &[u32] = if in1 {
                    let rel = (b1 - b_base) as usize;
                    &data.band_ids[data.band_off[rel] as usize..data.band_off[rel + 1] as usize]
                } else {
                    &[]
                };
                if ids0.is_empty() && ids1.is_empty() {
                    continue;
                }
                let ys = f32x4::splat(simd, ly) + sub4;
                let max_spans = ids0.len() + ids1.len();
                for r in raw.iter_mut() {
                    r.clear();
                    if r.capacity() < max_spans {
                        r.reserve(max_spans - r.len());
                    }
                }
                let mut sorted = [true; 4];
                let split_y = if in0 {
                    (b1 * bucket_h) as f32
                } else {
                    f32::NEG_INFINITY
                };
                let no_discs = discs.is_empty();
                for (ids, min_y_lo) in [(ids0, f32::NEG_INFINITY), (ids1, split_y)] {
                    for &pid in ids {
                        let idx = pid as usize;
                        if no_discs || idx < n_pieces {
                            let [py_lo, py_hi, body_y0, body_y1] = piece_y[idx];
                            if py_hi <= ly || py_lo >= ly1 || py_lo < min_y_lo {
                                continue;
                            }
                            let pc = &pieces[idx];
                            let (xl, xr) = if ly >= body_y0 && ly1 <= body_y1 {
                                let e0 = pc.edges[0];
                                let e1 = pc.edges[1];
                                let dx_w = (e0.0 - e1.0).mul_add(e0.3, e1.2 - e0.2);
                                let xl = (ys - f32x4::splat(simd, e0.0))
                                    .mul_add(f32x4::splat(simd, e0.3), f32x4::splat(simd, e0.2));
                                (xl, xl + f32x4::splat(simd, dx_w))
                            } else {
                                let mut xl = inf_v;
                                let mut xr = neg_inf_v;
                                for &(ey0, ey1, ex0, slope) in &pc.edges {
                                    let ey0_v = f32x4::splat(simd, ey0);
                                    let ey1_v = f32x4::splat(simd, ey1);
                                    let hit = ys.simd_ge(ey0_v) & ys.simd_lt(ey1_v);
                                    let xh = (ys - ey0_v).mul_add(
                                        f32x4::splat(simd, slope),
                                        f32x4::splat(simd, ex0),
                                    );
                                    xl = hit.select(xl.min(xh), xl);
                                    xr = hit.select(xr.max(xh), xr);
                                }
                                (xl, xr)
                            };
                            push_span(raw, &mut sorted, xl.to_array(), xr.to_array());
                        } else {
                            let [dx, dy_c] = discs[idx - n_pieces];
                            if dy_c + radius <= ly
                                || dy_c - radius >= ly1
                                || dy_c - radius < min_y_lo
                            {
                                continue;
                            }
                            let dd = ys - f32x4::splat(simd, dy_c);
                            let rem = r2_v - dd * dd;
                            let hit = rem.simd_gt(zero);
                            let hw = rem.max(zero).sqrt();
                            let cx_v = f32x4::splat(simd, dx);
                            let la = hit.select(cx_v - hw, inf_v).to_array();
                            let ra = hit.select(cx_v + hw, neg_inf_v).to_array();
                            push_span(raw, &mut sorted, la, ra);
                        }
                    }
                }
                let one_v = f32x4::splat(simd, 1.0);
                // Track dirty 16-pixel blocks: fits in a single register `u64`
                // for `span_w <= 1024` (avoids per-row stack bitset zeroing),
                // with a 16-word fallback up to 16,384 px = MAX_SURFACE.
                if span_w <= 1024 {
                    let mut dirty0 = 0u64;
                    for (k, r) in raw.iter_mut().enumerate() {
                        if r.is_empty() {
                            continue;
                        }
                        if !sorted[k] && r.len() > 1 {
                            for i in 1..r.len() {
                                let key = r[i];
                                let mut j = i;
                                while j > 0 && r[j - 1].0 > key.0 {
                                    r[j] = r[j - 1];
                                    j -= 1;
                                }
                                r[j] = key;
                            }
                        }
                        let mut cur = r[0];
                        let mut accumulate = |a: f32, b: f32| {
                            let ca = (a + ox).max(clip_lo_f);
                            let cb = (b + ox).min(clip_hi_f);
                            if ca >= cb {
                                return;
                            }
                            let p0 = (ca.floor() as usize).saturating_sub(clip_x0);
                            let p1 = ((cb.ceil() as usize).saturating_sub(clip_x0)).min(span_w);
                            if p0 >= p1 {
                                return;
                            }
                            let blk0 = p0 >> 4;
                            let blk1 = (p1 - 1) >> 4;
                            for blk in blk0..=blk1 {
                                dirty0 |= 1u64 << blk;
                            }
                            let p0_x = (clip_x0 + p0) as f32;
                            if p0 + 1 == p1 {
                                cov_buf[p0] = (cb - ca).mul_add(0.25, cov_buf[p0]);
                            } else {
                                cov_buf[p0] = (p0_x + 1.0 - ca).mul_add(0.25, cov_buf[p0]);
                                for c in &mut cov_buf[p0 + 1..p1 - 1] {
                                    *c += 0.25;
                                }
                                let last_x = (clip_x0 + p1 - 1) as f32;
                                cov_buf[p1 - 1] = (cb - last_x).mul_add(0.25, cov_buf[p1 - 1]);
                            }
                        };
                        for &(a, b) in &r[1..] {
                            if a <= cur.1 {
                                cur.1 = cur.1.max(b);
                            } else {
                                accumulate(cur.0, cur.1);
                                cur = (a, b);
                            }
                        }
                        accumulate(cur.0, cur.1);
                    }
                    if dirty0 != 0 {
                        let row_dst =
                            &mut dst[(py - band_y0) * w + clip_x0..(py - band_y0) * w + clip_x1];
                        let mut bits = dirty0;
                        while bits != 0 {
                            let bit = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let start = bit << 4;
                            let end = (start + 16).min(span_w);
                            let (cov_chunks, cov_rem) = cov_buf[start..end].as_chunks_mut::<4>();
                            let (dst_chunks, dst_rem) = row_dst[start..end].as_chunks_mut::<4>();
                            for (cc, dd) in cov_chunks.iter_mut().zip(dst_chunks.iter_mut()) {
                                if (cc[0].to_bits()
                                    | cc[1].to_bits()
                                    | cc[2].to_bits()
                                    | cc[3].to_bits())
                                    == 0
                                {
                                    continue;
                                }
                                let vals = *cc;
                                *cc = [0.0; 4];
                                let cov4 = f32x4::load_array(simd, vals).min(one_v);
                                P::blend_four(
                                    simd, dd, packed, &stored, stored_vec, sa, opaque, cov4,
                                );
                            }
                            for (c_slot, dst_px) in cov_rem.iter_mut().zip(dst_rem.iter_mut()) {
                                let cov = *c_slot;
                                if cov > 0.0 {
                                    *c_slot = 0.0;
                                    let c = cov.min(1.0);
                                    dst_px.blend_one(
                                        simd, packed, &stored, stored_vec, sa, opaque, c,
                                    );
                                }
                            }
                        }
                    }
                } else {
                    let mut dirty = [0u64; 16];
                    let n_words = span_w.div_ceil(16 * 64).min(16);
                    let mut any_dirty = false;
                    for (k, r) in raw.iter_mut().enumerate() {
                        if r.is_empty() {
                            continue;
                        }
                        if !sorted[k] && r.len() > 1 {
                            for i in 1..r.len() {
                                let key = r[i];
                                let mut j = i;
                                while j > 0 && r[j - 1].0 > key.0 {
                                    r[j] = r[j - 1];
                                    j -= 1;
                                }
                                r[j] = key;
                            }
                        }
                        let mut cur = r[0];
                        let mut accumulate = |a: f32, b: f32| {
                            let ca = (a + ox).max(clip_lo_f);
                            let cb = (b + ox).min(clip_hi_f);
                            if ca >= cb {
                                return;
                            }
                            let p0 = (ca.floor() as usize).saturating_sub(clip_x0);
                            let p1 = ((cb.ceil() as usize).saturating_sub(clip_x0)).min(span_w);
                            if p0 >= p1 {
                                return;
                            }
                            any_dirty = true;
                            let blk0 = p0 >> 4;
                            let blk1 = (p1 - 1) >> 4;
                            for blk in blk0..=blk1 {
                                let word = blk >> 6;
                                if word < dirty.len() {
                                    dirty[word] |= 1u64 << (blk & 63);
                                }
                            }
                            let p0_x = (clip_x0 + p0) as f32;
                            if p0 + 1 == p1 {
                                cov_buf[p0] = (cb - ca).mul_add(0.25, cov_buf[p0]);
                            } else {
                                cov_buf[p0] = (p0_x + 1.0 - ca).mul_add(0.25, cov_buf[p0]);
                                for c in &mut cov_buf[p0 + 1..p1 - 1] {
                                    *c += 0.25;
                                }
                                let last_x = (clip_x0 + p1 - 1) as f32;
                                cov_buf[p1 - 1] = (cb - last_x).mul_add(0.25, cov_buf[p1 - 1]);
                            }
                        };
                        for &(a, b) in &r[1..] {
                            if a <= cur.1 {
                                cur.1 = cur.1.max(b);
                            } else {
                                accumulate(cur.0, cur.1);
                                cur = (a, b);
                            }
                        }
                        accumulate(cur.0, cur.1);
                    }
                    if any_dirty {
                        let row_dst =
                            &mut dst[(py - band_y0) * w + clip_x0..(py - band_y0) * w + clip_x1];
                        for (wi, &word_val) in dirty[..n_words].iter().enumerate() {
                            let mut bits = word_val;
                            while bits != 0 {
                                let bit = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                let start = (wi * 64 + bit) << 4;
                                let end = (start + 16).min(span_w);
                                let (cov_chunks, cov_rem) =
                                    cov_buf[start..end].as_chunks_mut::<4>();
                                let (dst_chunks, dst_rem) =
                                    row_dst[start..end].as_chunks_mut::<4>();
                                for (cc, dd) in cov_chunks.iter_mut().zip(dst_chunks.iter_mut()) {
                                    if (cc[0].to_bits()
                                        | cc[1].to_bits()
                                        | cc[2].to_bits()
                                        | cc[3].to_bits())
                                        == 0
                                    {
                                        continue;
                                    }
                                    let vals = *cc;
                                    *cc = [0.0; 4];
                                    let cov4 = f32x4::load_array(simd, vals).min(one_v);
                                    P::blend_four(
                                        simd, dd, packed, &stored, stored_vec, sa, opaque, cov4,
                                    );
                                }
                                for (c_slot, dst_px) in cov_rem.iter_mut().zip(dst_rem.iter_mut()) {
                                    let cov = *c_slot;
                                    if cov > 0.0 {
                                        *c_slot = 0.0;
                                        let c = cov.min(1.0);
                                        dst_px.blend_one(
                                            simd, packed, &stored, stored_vec, sa, opaque, c,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    );
}

/// Shades a solid-colour edge-tiled draw into `dst` (either `[f32; 4]` or
/// direct `[half::f16; 4]`) using fused coverage accumulation.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::too_many_arguments,
    reason = "surface dimensions fit u16/i32 and exact 1.0 enables direct stores"
)]
#[inline(never)]
fn shade_draw_solid<S: Simd, P: PixelTarget>(
    simd: S,
    acc: &mut Compiler,
    dst: &mut [P],
    w: usize,
    band_y0: usize,
    (edges, offset): (&EdgeTiles, super::tiles::Fixed),
    bbox: crate::render::lower::DrawBox,
    color: [f32; 4],
    space: cherenkov::BlendSpace,
    clip_rect: Option<IRect>,
) {
    let bh = dst.len() / w;
    let mut first = usize::from(bbox.y0).max(band_y0);
    let mut last = usize::from(bbox.y1).min(band_y0 + bh);
    let mut draw_x0 = usize::from(bbox.x0).min(w);
    let mut draw_x1 = usize::from(bbox.x1).min(w);
    if let Some(rect) = clip_rect {
        first = first.max(rect.y0.max(0) as usize);
        last = last.min(rect.y1.max(0) as usize);
        draw_x0 = draw_x0.max(rect.x0.max(0) as usize).min(w);
        draw_x1 = draw_x1.min(rect.x1.max(0) as usize).min(w);
    }
    if first >= last || draw_x0 >= draw_x1 {
        return;
    }
    let local_w = draw_x1 - draw_x0;
    let local_offset = offset.shift_x(-(draw_x0 as i32));
    acc.prepare(edges, local_offset, first..last, local_w);
    simd.vectorize(
        #[inline(always)]
        move || {
            let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                convert_packed::<S, true>(simd, color)
            } else {
                color
            };
            let packed = P::pack_stored(stored);
            let stored_vec = f32x4::load_array(simd, stored);
            let sa = stored[3];
            let opaque = sa == 1.0;
            let inv_a = simd.splat_f32x4(1.0 - sa);
            let row_base = (first - band_y0) * w + draw_x0;
            acc.rows_fused(
                last - first,
                dst,
                #[inline(always)]
                |dst, y, range, constant| {
                    let base = row_base + y * w;
                    P::composite_uniform(
                        simd,
                        &mut dst[base + range.start..base + range.end],
                        constant,
                        packed,
                        &stored,
                        stored_vec,
                        sa,
                        opaque,
                        inv_a,
                    );
                },
                #[inline(always)]
                |dst, y, x, cov| {
                    dst[row_base + y * w + x]
                        .blend_one(simd, packed, &stored, stored_vec, sa, opaque, cov);
                },
                #[inline(always)]
                |dst, y, range, run| {
                    let base = row_base + y * w;
                    let row_dst = &mut dst[base + range.start..base + range.end];
                    match run {
                        Run::Uniform(c) => P::composite_uniform(
                            simd, row_dst, c.0, packed, &stored, stored_vec, sa, opaque, inv_a,
                        ),
                        Run::Samples(c) => P::composite_source(
                            simd, row_dst, c, packed, &stored, stored_vec, sa, opaque,
                        ),
                        Run::Slice(c) => P::composite_source(
                            simd, row_dst, c, packed, &stored, stored_vec, sa, opaque,
                        ),
                    }
                },
            );
        },
    );
}

impl Band<'_> {
    /// Analytically shades an axis-aligned rectangle `[x0, y0, x1, y1]` into
    /// the top isolation buffer without edge integration or row bitset scans.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::too_many_lines,
        reason = "clamped surface pixel indices fit usize and f32; solid and general paint paths stay together"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn rect<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        rect: [f32; 4],
        paint: &PaintData,
        clip: Option<&ClipCoverage<'_>>,
    ) {
        if let PaintData::Solid(color) = paint
            && matches!(clip, None | Some(ClipCoverage::Rect(_)))
        {
            let clip_rect = match clip {
                Some(ClipCoverage::Rect(cr)) => Some(*cr),
                _ => None,
            };
            let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
            shade_rect_solid(simd, dst, self.w, self.y0, rect, *color, space, clip_rect);
            return;
        }
        let bh = self.fb.len() / self.w;
        let [mut rx0, mut ry0, mut rx1, mut ry1] = rect;
        let active_clip = if let Some(ClipCoverage::Rect(cr)) = clip {
            rx0 = rx0.max(cr.x0.max(0) as f32);
            ry0 = ry0.max(cr.y0.max(0) as f32);
            rx1 = rx1.min(cr.x1.max(0) as f32);
            ry1 = ry1.min(cr.y1.max(0) as f32);
            None
        } else {
            clip
        };
        rx0 = rx0.clamp(0.0, self.w as f32);
        rx1 = rx1.clamp(0.0, self.w as f32);
        let band_y0 = self.y0 as f32;
        let band_y1 = (self.y0 + bh) as f32;
        ry0 = ry0.clamp(band_y0, band_y1);
        ry1 = ry1.clamp(band_y0, band_y1);
        if rx0 >= rx1 || ry0 >= ry1 {
            return;
        }
        let y_start = ry0.floor() as usize;
        let y_end = (ry1.ceil() as usize).min(self.y0 + bh);
        let x_start = rx0.floor() as usize;
        let x_end = (rx1.ceil() as usize).min(self.w);
        if y_start >= y_end || x_start >= x_end {
            return;
        }
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        let single_col = x_start + 1 == x_end;
        let left_frac = if single_col {
            rx1 - rx0
        } else if rx0 > x_start as f32 {
            (x_start + 1) as f32 - rx0
        } else {
            0.0
        };
        let right_frac = if !single_col && rx1 < x_end as f32 {
            rx1 - (x_end - 1) as f32
        } else {
            0.0
        };
        let mid_x0 = if left_frac > 0.0 {
            x_start + 1
        } else {
            x_start
        };
        let mid_x1 = if right_frac > 0.0 { x_end - 1 } else { x_end };
        let mut src = [const { MaybeUninit::<[f32; 4]>::uninit() }; SPAN_CHUNK];
        for py in y_start..y_end {
            let row_cov = ((py + 1) as f32).min(ry1) - (py as f32).max(ry0);
            if row_cov <= 0.0 {
                continue;
            }
            let row_off = (py - self.y0) * self.w;
            let row_dst = &mut dst[row_off..row_off + self.w];
            if single_col {
                shade_run(
                    simd,
                    row_dst,
                    Run::Uniform(super::coverage::Uniform(row_cov * left_frac)),
                    x_start..x_start + 1,
                    py,
                    self.w,
                    paint,
                    active_clip,
                    space,
                    &mut src,
                );
            } else {
                if left_frac > 0.0 {
                    shade_run(
                        simd,
                        row_dst,
                        Run::Uniform(super::coverage::Uniform(row_cov * left_frac)),
                        x_start..x_start + 1,
                        py,
                        self.w,
                        paint,
                        active_clip,
                        space,
                        &mut src,
                    );
                }
                if mid_x0 < mid_x1 {
                    shade_run(
                        simd,
                        row_dst,
                        Run::Uniform(super::coverage::Uniform(row_cov)),
                        mid_x0..mid_x1,
                        py,
                        self.w,
                        paint,
                        active_clip,
                        space,
                        &mut src,
                    );
                }
                if right_frac > 0.0 {
                    shade_run(
                        simd,
                        row_dst,
                        Run::Uniform(super::coverage::Uniform(row_cov * right_frac)),
                        x_end - 1..x_end,
                        py,
                        self.w,
                        paint,
                        active_clip,
                        space,
                        &mut src,
                    );
                }
            }
        }
    }

    /// Analytically shades a solid-colour axis-aligned ellipse `[cx, cy, rx, ry]`
    /// directly into the top isolation buffer without `EdgeTiles` or `Compiler`.
    fn ellipse<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        ellipse: [f32; 4],
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(rect)) => Some(*rect),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_ellipse_solid(
            simd, dst, self.w, self.y0, ellipse, bbox, color, space, clip_rect,
        );
    }

    /// Analytically shades a solid-colour axis-aligned rounded rectangle
    /// directly into the top isolation buffer without `EdgeTiles` or `Compiler`.
    #[expect(
        clippy::too_many_arguments,
        reason = "analytic rounded-rect parameters"
    )]
    fn rounded_rect<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        rect: [f32; 4],
        radii: [f32; 4],
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(cr)) => Some(*cr),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_rounded_rect_solid(
            simd, dst, self.w, self.y0, rect, radii, bbox, color, space, clip_rect,
        );
    }

    /// Analytically shades a solid-colour undashed line stroke (oriented rect
    /// with optional round caps) directly into the top isolation buffer.
    #[expect(clippy::too_many_arguments, reason = "analytic capsule parameters")]
    fn capsule<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        ends: [f32; 4],
        geom: [f32; 8],
        radius: f32,
        round_caps: [bool; 2],
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(rect)) => Some(*rect),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_capsule_solid(
            simd, dst, self.w, self.y0, ends, geom, radius, round_caps, bbox, color, space,
            clip_rect,
        );
    }

    /// Analytically shades a solid-colour simple convex polygon (`3..=8`
    /// vertices) directly into the top isolation buffer without `EdgeTiles` or
    /// `Compiler`.
    #[expect(clippy::too_many_arguments, reason = "analytic polygon parameters")]
    fn convex_poly<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        verts: &[[f32; 2]; 8],
        count: u8,
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(rect)) => Some(*rect),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_convex_poly_solid(
            simd, dst, self.w, self.y0, verts, count, bbox, color, space, clip_rect,
        );
    }

    /// Analytically shades a solid-colour undashed open polyline stroke (`3..=8`
    /// vertices) as the exact set union of its segment rectangles, outer join
    /// wedges/discs, and caps without `EdgeTiles`, `Sweep`, or `Compiler`.
    #[expect(clippy::too_many_arguments, reason = "analytic polyline parameters")]
    fn polyline<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        verts: &[[f32; 2]; 8],
        count: u8,
        radius: f32,
        caps: [u8; 2],
        join: u8,
        miter_limit: f32,
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(rect)) => Some(*rect),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_polyline_solid(
            simd,
            dst,
            self.w,
            self.y0,
            verts,
            count,
            radius,
            caps,
            join,
            miter_limit,
            bbox,
            color,
            space,
            clip_rect,
        );
    }

    /// Analytically shades a pre-bucketed arbitrary-length solid open polyline
    /// stroke (`>= 9` vertices) by computing the exact 4-subrow set union of
    /// its band-local convex pieces and round cap/join discs.
    #[expect(
        clippy::too_many_arguments,
        reason = "analytic long-polyline parameters"
    )]
    fn long_polyline<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        buffers: &mut Buffers,
        data: &crate::render::lower::LongPolyline,
        offset: [f32; 2],
        bbox: crate::render::lower::DrawBox,
        color: [f32; 4],
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let clip_rect = match clip {
            Some(ClipCoverage::Rect(rect)) => Some(*rect),
            _ => None,
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_long_polyline_solid(
            simd, dst, self.w, self.y0, buffers, data, offset, bbox, color, space, clip_rect,
        );
    }

    /// Queries and rasterizes one draw's visible boundaries, placed at
    /// `offset`, into the top isolation buffer.
    #[expect(
        clippy::too_many_arguments,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "the draw context travels together; surface dimensions fit u16/i32"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn draw<S: Simd>(
        &mut self,
        simd: S,
        acc: &mut Compiler,
        stack: &mut Vec<Plane>,
        (edges, offset): (&EdgeTiles, super::tiles::Fixed),
        bbox: crate::render::lower::DrawBox,
        paint: &PaintData,
        clip: Option<&ClipCoverage<'_>>,
    ) {
        if let PaintData::Solid(color) = paint
            && matches!(clip, None | Some(ClipCoverage::Rect(_)))
        {
            let clip_rect = match clip {
                Some(ClipCoverage::Rect(rect)) => Some(*rect),
                _ => None,
            };
            let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
            shade_draw_solid(
                simd,
                acc,
                dst,
                self.w,
                self.y0,
                (edges, offset),
                bbox,
                *color,
                space,
                clip_rect,
            );
            return;
        }
        let bh = self.fb.len() / self.w;
        let mut first = usize::from(bbox.y0).max(self.y0);
        let mut last = usize::from(bbox.y1).min(self.y0 + bh);
        let mut draw_x0 = usize::from(bbox.x0).min(self.w);
        let mut draw_x1 = usize::from(bbox.x1).min(self.w);
        if let Some(ClipCoverage::Rect(rect)) = clip {
            first = first.max(rect.y0.max(0) as usize);
            last = last.min(rect.y1.max(0) as usize);
            draw_x0 = draw_x0.max(rect.x0.max(0) as usize).min(self.w);
            draw_x1 = draw_x1.min(rect.x1.max(0) as usize).min(self.w);
        }
        if first >= last || draw_x0 >= draw_x1 {
            return;
        }
        let local_w = draw_x1 - draw_x0;
        let local_offset = offset.shift_x(-(draw_x0 as i32));
        acc.prepare(edges, local_offset, first..last, local_w);
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        let mut src = [const { MaybeUninit::<[f32; 4]>::uninit() }; SPAN_CHUNK];
        acc.rows(last - first, |y, range, run| {
            let py = first + y;
            let row = (py - self.y0) * self.w;
            shade_run(
                simd,
                &mut dst[row..row + self.w],
                run,
                range.start + draw_x0..range.end + draw_x0,
                py,
                self.w,
                paint,
                clip,
                space,
                &mut src,
            );
        });
    }

    /// Rasterizes a blurred rounded box: analytic coverage per pixel in
    /// `bbox` ∩ band.
    #[expect(
        clippy::too_many_arguments,
        reason = "the shadow item's fields travel together"
    )]
    fn shadow<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        rbox: &[f32; 4],
        radii: &[f32; 4],
        sigma_eff: f32,
        color: &[f32; 4],
        bbox: IRect,
        clip: Option<ClipCoverage<'_>>,
    ) {
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        shade_shadow_rows(
            simd, dst, self.w, self.y0, rbox, radii, sigma_eff, color, space, bbox, clip, None,
            None,
        );
    }

    /// Composites `capture`'s rows over the band's top inside `bounds`,
    /// under `clip` — the member's backdrop sample — blending in
    /// `member_space`.
    /// Samples `capture` under `clip` with the member's `effect`
    /// (`SampleEffect::None` reads the capture unchanged) at full
    /// strength — the member's own scope attenuates it at composite.
    /// Writes are `clip`-coverage-gated: nothing lands outside the
    /// member clip.
    #[expect(
        clippy::too_many_arguments,
        reason = "one sample item's fields plus the band's plane stack"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn sample<S: Simd>(
        &mut self,
        simd: S,
        capture: &Capture,
        bounds: IRect,
        clip: Option<ClipCoverage<'_>>,
        effect: &SampleEffect,
        union: Option<&UnionSample>,
        member_space: cherenkov::BlendSpace,
        stack: &mut [Plane],
    ) {
        let bh = self.fb.len() / self.w;
        let y_lo = usize::try_from(bounds.y0)
            .unwrap_or(0)
            .max(self.y0)
            .max(capture.device_rows.0);
        let y_hi = usize::try_from(bounds.y1)
            .unwrap_or(0)
            .min(self.y0 + bh)
            .min(capture.device_rows.1);
        let x_lo = usize::try_from(bounds.x0)
            .unwrap_or(0)
            .max(capture.device_cols.0)
            .min(self.w);
        let x_hi = usize::try_from(bounds.x1)
            .unwrap_or(0)
            .min(capture.device_cols.1)
            .min(self.w);
        if y_lo >= y_hi || x_lo >= x_hi {
            return;
        }
        #[cfg(feature = "shaders")]
        if let SampleEffect::Shader(shader) = effect {
            self.sample_shader(
                simd,
                capture,
                (x_lo, x_hi, y_lo, y_hi),
                clip,
                shader,
                union,
                member_space,
                stack,
            );
            return;
        }
        let needs_field = union.is_some() || matches!(effect, SampleEffect::Sdf(_));
        let (dst, space) = top(&mut *self.fb, self.space, stack);
        for py in y_lo..y_hi {
            let row = (py - self.y0) * self.w;
            // The kept row's start, read only by a 1:1 capture's texel
            // reads, whose device rows are its texel rows.
            let crow = py.saturating_sub(capture.y0) * capture.w;
            for px in x_lo..x_hi {
                // A union member's composite coverage is its antialiased
                // ownership weight times the AA coverage of
                // `field < outer`, replacing the member's clip coverage
                // (the item's clip then carries the ancestors only);
                // the field is also what SDF effects read.
                let mut cc = clip_cov(clip, self.w, px, py);
                if cc <= 0.0 {
                    continue;
                }
                let field = if needs_field {
                    let (field, coverage) = sample_field(effect, union, px, py);
                    cc *= coverage;
                    if cc <= 0.0 {
                        continue;
                    }
                    field
                } else {
                    (0.0, 0.0, 0.0)
                };
                let c = match effect {
                    SampleEffect::None => capture.read(simd, pixel_sample(capture, px, py, crow)),
                    SampleEffect::Color(m) => {
                        color_matrix(m, capture.read(simd, pixel_sample(capture, px, py, crow)))
                    }
                    SampleEffect::Sdf(sdf) => sdf_sample(simd, capture, sdf, field, px, py, crow),
                    #[cfg(feature = "shaders")]
                    SampleEffect::Shader(_) => unreachable!("shader members run `sample_shader`"),
                };
                member_over(simd, &mut dst[row + px], c, cc, (member_space, space));
            }
        }
    }

    /// [`Band::sample`] for a backdrop shader member: the band's pixels
    /// inside `x_lo..x_hi` × `y_lo..y_hi` run through the member's program
    /// [`LANES`](cherenkov_shader::lanes::LANES) at a time, laid out as
    /// 2×2 quads aligned to even device coordinates — a quad's pixels
    /// outside the member still run, as GPU helper invocations do, so
    /// derivatives see their neighbours — and the results composite as
    /// every other member effect's do.
    #[cfg(feature = "shaders")]
    #[expect(
        clippy::too_many_arguments,
        reason = "one sample item's fields plus the band's plane stack"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel coordinates and capture extents are small"
    )]
    fn sample_shader<S: Simd>(
        &mut self,
        simd: S,
        capture: &Capture,
        (x_lo, x_hi, y_lo, y_hi): (usize, usize, usize, usize),
        clip: Option<ClipCoverage<'_>>,
        shader: &crate::render::lower::ShaderEffect,
        union: Option<&UnionSample>,
        member_space: cherenkov::BlendSpace,
        stack: &mut [Plane],
    ) {
        use cherenkov_shader::lanes::LANES;
        let compiled = &*shader.program;
        let program = &compiled.program;
        let mut regs = program.registers();
        for (&reg, &value) in compiled.params.iter().zip(shader.params.iter()) {
            regs.splat(reg, value);
        }
        let mut host = BackdropHost {
            simd,
            capture,
            own: &shader.clip,
            union,
        };
        let inputs = [
            (compiled.origin[0], capture.x0 as f32),
            (compiled.origin[1], capture.ry0 as f32),
            (compiled.size[0], capture.w as f32),
            (compiled.size[1], capture.rh as f32),
            (compiled.scale, capture.scale.get()),
            (compiled.levels, (capture.levels.len() + 1) as f32),
        ];
        let m = shader.local;
        let (dst, space) = top(&mut *self.fb, self.space, stack);
        let mut cover = [0.0f32; LANES];
        let mut at = [0usize; LANES];
        for qy in (y_lo & !1..y_hi).step_by(2) {
            for x0 in (x_lo & !1..x_hi).step_by(LANES / 2) {
                let mut active = [false; LANES];
                for l in 0..LANES {
                    let px = x0 + (l >> 2) * 2 + (l & 1);
                    let py = qy + ((l >> 1) & 1);
                    let (x, y) = (px as f32 + 0.5, py as f32 + 0.5);
                    let ((d, nx, ny), coverage, own) = shader_field(&shader.clip, union, x, y);
                    let inside = (x_lo..x_hi).contains(&px) && (y_lo..y_hi).contains(&py);
                    let cc = if inside {
                        clip_cov(clip, self.w, px, py) * coverage
                    } else {
                        0.0
                    };
                    active[l] = cc > 0.0;
                    cover[l] = cc;
                    at[l] = (py - self.y0) * self.w + px;
                    let values = [
                        x,
                        y,
                        d,
                        nx,
                        ny,
                        own,
                        shader.size[0],
                        shader.size[1],
                        shader.scale,
                        m[0].mul_add(x, m[2].mul_add(y, m[4])),
                        m[1].mul_add(x, m[3].mul_add(y, m[5])),
                    ];
                    for (&reg, value) in compiled.pixel.iter().zip(values) {
                        regs.get_mut(reg)[l] = value;
                    }
                }
                if !active.contains(&true) {
                    continue;
                }
                // Reset every run: the shader may write its private inputs.
                for (reg, value) in inputs {
                    regs.splat(reg, value);
                }
                let done = program.run(&mut regs, active, &mut host);
                let result = program.result();
                for l in 0..LANES {
                    if !done[l] {
                        continue;
                    }
                    let c = std::array::from_fn(|k| regs.get(result[k])[l]);
                    member_over(simd, &mut dst[at[l]], c, cover[l], (member_space, space));
                }
            }
        }
    }

    /// Clipped mask bounds inside the current band: `(mx0, my0, x_lo..x_hi, y_lo..y_hi)`.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "mask dimensions are bounded by surface/glyph sizes"
    )]
    #[inline]
    fn mask_bounds(
        &self,
        mx0: i32,
        my0: i32,
        mw: u32,
        mh: u32,
    ) -> Option<(Range<usize>, Range<usize>)> {
        let bh = self.fb.len() / self.w;
        let x_lo = usize::try_from(mx0).unwrap_or(0).min(self.w);
        let x_hi = usize::try_from(mx0 + mw as i32).unwrap_or(0).min(self.w);
        let y_lo = usize::try_from(my0)
            .unwrap_or(0)
            .saturating_sub(self.y0)
            .min(bh);
        let y_hi = usize::try_from(my0 + mh as i32)
            .unwrap_or(0)
            .saturating_sub(self.y0)
            .min(bh);
        (y_lo < y_hi && x_lo < x_hi).then_some((x_lo..x_hi, y_lo..y_hi))
    }

    /// Rasterizes one glyph mask instance: `mask` rows intersecting the
    /// band composite `paint * mask * clipcov`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the glyph context travels together"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn glyph<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        mask_ref: &crate::render::glyph::GlyphMaskRef,
        ox: i32,
        oy: i32,
        paint: &PaintData,
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let Some(mask) = mask_ref.get() else { return };
        self.glyph_mask(simd, stack, mask, ox, oy, paint, clip);
    }

    #[expect(
        clippy::cast_possible_wrap,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::float_cmp,
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "glyph coordinates and pixel indices are small; exact 1.0 enables direct stores"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn glyph_mask<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        mask: &crate::render::glyph::GlyphMask,
        ox: i32,
        oy: i32,
        paint: &PaintData,
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let (mx0, my0) = (ox + mask.left, oy + mask.top);
        let Some((x_range, y_range)) = self.mask_bounds(mx0, my0, mask.w, mask.h) else {
            return;
        };
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        // Fast path for solid-colour text with no non-rect clip (the dominant case):
        // hoist colour space conversion, rect clipping, and SIMD vectorization once
        // per glyph instead of per tiny non-zero scanline run.
        if let PaintData::Solid(color) = paint
            && matches!(clip, None | Some(ClipCoverage::Rect(_)))
        {
            let (mut x_lo, mut x_hi) = (x_range.start, x_range.end);
            let (mut y_lo, mut y_hi) = (y_range.start, y_range.end);
            if let Some(ClipCoverage::Rect(rect)) = clip {
                x_lo = x_lo.max(rect.x0.max(0) as usize);
                x_hi = x_hi.min(rect.x1.max(0) as usize);
                let ry0 = (rect.y0.max(0) as usize).saturating_sub(self.y0);
                let ry1 = (rect.y1.max(0) as usize).saturating_sub(self.y0);
                y_lo = y_lo.max(ry0);
                y_hi = y_hi.min(ry1);
                if x_lo >= x_hi || y_lo >= y_hi {
                    return;
                }
            }
            let color = *color;
            let w = self.w;
            let y0 = self.y0;
            let mw = mask.w as usize;
            let m_lo = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
            let span_len = x_hi - x_lo;
            let cov_all = &mask.cov;
            simd.vectorize(
                #[inline(always)]
                move || {
                    const INV_255: f32 = 1.0 / 255.0;
                    let stored = if space == cherenkov::BlendSpace::SrgbEncoded {
                        convert_packed::<S, true>(simd, color)
                    } else {
                        color
                    };
                    let stored_vec = f32x4::load_array(simd, stored);
                    let stored_unit = simd.mul_f32x4(stored_vec, simd.splat_f32x4(INV_255));
                    let sa_unit = stored[3] * INV_255;
                    let opaque = stored[3] == 1.0;
                    for y in y_lo..y_hi {
                        let py = y0 + y;
                        let m_row = usize::try_from(py as i32 - my0).unwrap_or(0) * mw + m_lo;
                        let cov = &cov_all[m_row..m_row + span_len];
                        let dst_row = &mut dst[y * w + x_lo..y * w + x_hi];
                        let mut i = 0;
                        while i < span_len {
                            if i + 4 <= span_len
                                && u32::from_ne_bytes([cov[i], cov[i + 1], cov[i + 2], cov[i + 3]])
                                    == 0
                            {
                                i += 4;
                                continue;
                            }
                            let m = cov[i];
                            if m != 0 {
                                if m == 255 && opaque {
                                    dst_row[i] = stored;
                                } else {
                                    let mf = f32::from(m);
                                    let scaled = simd.mul_f32x4(stored_unit, simd.splat_f32x4(mf));
                                    let inv = simd.splat_f32x4(sa_unit.mul_add(-mf, 1.0));
                                    dst_row[i] = simd
                                        .add_f32x4(
                                            scaled,
                                            simd.mul_f32x4(
                                                f32x4::load_array(simd, dst_row[i]),
                                                inv,
                                            ),
                                        )
                                        .to_array();
                                }
                            }
                            i += 1;
                        }
                    }
                },
            );
            return;
        }
        let (x_lo, x_hi) = (x_range.start, x_range.end);
        let mut src = [const { MaybeUninit::<[f32; 4]>::uninit() }; SPAN_CHUNK];
        let m_lo = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
        for y in y_range {
            let py = self.y0 + y;
            let row = usize::try_from(py as i32 - my0).unwrap_or(0) * mask.w as usize;
            let cov = &mask.cov[row + m_lo..row + m_lo + (x_hi - x_lo)];
            let mut start = 0;
            while start < cov.len() {
                while start < cov.len() && cov[start] == 0 {
                    start += 1;
                }
                let mut end = start;
                while end < cov.len() && cov[end] != 0 {
                    end += 1;
                }
                if start < end {
                    shade_source(
                        simd,
                        &mut dst[y * self.w..(y + 1) * self.w],
                        &cov[start..end],
                        x_lo + start..x_lo + end,
                        py,
                        self.w,
                        paint,
                        clip,
                        space,
                        &mut src,
                    );
                }
                start = end;
            }
        }
    }

    /// Rasterizes one `f32` convolved silhouette shadow mask.
    #[expect(
        clippy::cast_possible_wrap,
        clippy::cast_possible_truncation,
        reason = "mask coordinates and pixel indices are small"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn silhouette<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut Vec<Plane>,
        mask: &crate::render::lower::SilhouetteMask,
        paint: &PaintData,
        clip: Option<&ClipCoverage<'_>>,
    ) {
        let (mx0, my0) = (mask.left, mask.top);
        let Some((x_range, y_range)) = self.mask_bounds(mx0, my0, mask.w, mask.h) else {
            return;
        };
        let (x_lo, x_hi) = (x_range.start, x_range.end);
        let (dst, space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        let mut src = [const { MaybeUninit::<[f32; 4]>::uninit() }; SPAN_CHUNK];
        let m_lo = usize::try_from(x_lo as i32 - mx0).unwrap_or(0);
        for y in y_range {
            let py = self.y0 + y;
            let row = usize::try_from(py as i32 - my0).unwrap_or(0) * mask.w as usize;
            let cov = &mask.cov[row + m_lo..row + m_lo + (x_hi - x_lo)];
            let mut start = 0;
            while start < cov.len() {
                while start < cov.len() && cov[start] <= 0.0 {
                    start += 1;
                }
                let mut end = start;
                while end < cov.len() && cov[end] > 0.0 {
                    end += 1;
                }
                if start < end {
                    shade_source(
                        simd,
                        &mut dst[y * self.w..(y + 1) * self.w],
                        &cov[start..end],
                        x_lo + start..x_lo + end,
                        py,
                        self.w,
                        paint,
                        clip,
                        space,
                        &mut src,
                    );
                }
                start = end;
            }
        }
    }

    /// Composites a projected local image over its parent-raster bounds.
    /// Each scanline starts the inverse homography's numerators and
    /// denominator at its first pixel centre and steps them across x; only
    /// the division is per sample.
    #[expect(
        clippy::cast_precision_loss,
        reason = "pixel indices are far below 2^53"
    )]
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn project<S: Simd>(
        &mut self,
        simd: S,
        stack: &mut [Plane],
        item: &super::lower::ProjectItem,
        clip: Option<ClipCoverage<'_>>,
    ) {
        let bh = self.fb.len() / self.w;
        let [x0, y0, x1, y1] = item.placed.bounds.map(|v| v as usize);
        let (x1, y_lo, y_hi) = (x1.min(self.w), y0.max(self.y0), y1.min(self.y0 + bh));
        let inverse = &item.placed.inverse;
        let step = [inverse.0[0][0], inverse.0[1][0], inverse.0[2][0]];
        for py in y_lo..y_hi {
            let mut q = inverse.map(x0 as f64 + 0.5, py as f64 + 0.5);
            for px in x0..x1 {
                let here = q;
                q = [q[0] + step[0], q[1] + step[1], q[2] + step[2]];
                let cc = clip_cov(clip, self.w, px, py);
                if cc <= 0.0 {
                    continue;
                }
                let sample = item.placed.image.sample(inverse, here);
                let src = sample.map(|v| v * item.opacity * cc);
                let (dst, space) = top(&mut *self.fb, self.space, stack);
                let i = (py - self.y0) * self.w + px;
                dst[i] = src_over(dst[i], member(simd, src, space));
            }
        }
    }

    /// Composites the popped isolation buffer onto the buffer below:
    /// the blend runs in the popped level's storage space (`src_space`,
    /// paired with its buffer), which is its declared `blend_space` for a
    /// semantic level or the parent's for a pass-through one — members
    /// already composited in it.
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::inline_always,
            reason = "compiled under the dispatched CPU level so mul_add is one instruction"
        ),
        inline(always)
    )]
    fn composite_isolate<S: Simd>(
        &mut self,
        simd: S,
        (scratch, src_space): (&[[f32; 4]], cherenkov::BlendSpace),
        opacity: f32,
        blend: (cherenkov::BlendMode, cherenkov::BlendSpace),
        clip: Option<ClipCoverage<'_>>,
        stack: &mut Vec<Plane>,
    ) {
        let (dst, dst_space) = top(&mut *self.fb, self.space, stack.as_mut_slice());
        let direct = blend.0 == cherenkov::BlendMode::Normal && src_space == dst_space;
        if !direct && !blend.0.is_destructive() {
            // Every other operator leaves the destination unchanged for a
            // transparent source, so the clip coverage scales the source
            // instead of bounding the whole composite. Only the pixels
            // under a non-empty source take the result. In a different
            // blend space the destination converts into `blended` a span
            // at a time and back; in its own space it blends in place.
            const SPAN: usize = 64;
            let mut source = [[0.0_f32; 4]; SPAN];
            let mut blended = [[0.0_f32; 4]; SPAN];
            for (row, (src_row, dst_row)) in scratch
                .chunks_exact(self.w)
                .zip(dst.chunks_exact_mut(self.w))
                .enumerate()
            {
                let py = self.y0 + row;
                for x0 in (0..self.w).step_by(SPAN) {
                    let n = SPAN.min(self.w - x0);
                    let mut any = false;
                    for (j, s) in source[..n].iter_mut().enumerate() {
                        let cc = clip_cov(clip, self.w, x0 + j, py);
                        *s = if cc > 0.0 {
                            src_row[x0 + j].map(|v| v * opacity * cc)
                        } else {
                            [0.0; 4]
                        };
                        any |= s.iter().any(|&channel| channel != 0.0);
                    }
                    if !any {
                        continue;
                    }
                    let (span, source) = (&mut dst_row[x0..x0 + n], &source[..n]);
                    if src_space == dst_space {
                        for (d, s) in span.iter_mut().zip(source) {
                            if s.iter().any(|&channel| channel != 0.0) {
                                *d = super::blend::blend(blend.0, *d, *s);
                            }
                        }
                        continue;
                    }
                    let blended = &mut blended[..n];
                    convert_span_into(simd, span, blended, src_space);
                    for (b, s) in blended.iter_mut().zip(source) {
                        *b = super::blend::blend(blend.0, *b, *s);
                    }
                    convert_span(simd, blended, src_space, dst_space);
                    for ((d, b), s) in span.iter_mut().zip(&*blended).zip(source) {
                        if s.iter().any(|&channel| channel != 0.0) {
                            *d = *b;
                        }
                    }
                }
            }
            return;
        }
        for (row, (src_row, dst_row)) in scratch
            .chunks_exact(self.w)
            .zip(dst.chunks_exact_mut(self.w))
            .enumerate()
        {
            let py = self.y0 + row;
            for (px, (&src, dst)) in src_row.iter().zip(dst_row).enumerate() {
                let cc = clip_cov(clip, self.w, px, py);
                if direct {
                    let s = src.map(|v| v * opacity * cc);
                    *dst = src_over(*dst, s);
                } else if cc > 0.0 {
                    // The clip limits the composite operation, including Clear
                    // and DestIn; multiplying only source alpha is not equivalent.
                    let source = src.map(|value| value * opacity);
                    let result =
                        composite(simd, blend.0, src_space, dst_space, src_space, *dst, source);
                    *dst = if cc >= 1.0 {
                        result
                    } else {
                        std::array::from_fn(|channel| {
                            cc.mul_add(result[channel] - dst[channel], dst[channel])
                        })
                    };
                }
            }
        }
    }
}

/// Rasterizes a full-surface mask with the same sparse compiler as draws.
/// The dense output is retained only by the mask's consumer.
pub fn coverage_mask(edges: &[Edge], rule: FillRule, w: usize, h: usize) -> Vec<f32> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    if cherenkov::lowering::proves_disjoint(edges) {
        let raw: Vec<_> = edges
            .iter()
            .copied()
            .map(super::tiles::IntegerEdge::from)
            .collect();
        return boundary_mask(&raw, w, h);
    }
    let raw: Vec<_> = edges
        .iter()
        .copied()
        .map(super::tiles::IntegerEdge::from)
        .collect();
    let edges = super::topology::Sweep::default().boundaries(&raw, rule);
    boundary_mask(edges.as_slice(), w, h)
}

/// A disjoint proof or topology compilation supplies the visible boundaries.
pub fn boundary_mask(edges: &[super::tiles::IntegerEdge], w: usize, h: usize) -> Vec<f32> {
    let edges = EdgeTiles::from_boundaries(edges);
    let mut mask = vec![0.0; w * h];
    if h <= BAND_H {
        let mut compiler = Compiler::default();
        compiler.prepare(&edges, super::tiles::Fixed::default(), 0..h, w);
        compiler.rows(h, |y, range, run| {
            for (i, x) in range.enumerate() {
                mask[y * w + x] = run.at(i);
            }
        });
        return mask;
    }
    mask.par_chunks_mut(BAND_H * w).enumerate().for_each_init(
        Compiler::default,
        |compiler, (band, slice)| {
            let y0 = band * BAND_H;
            let rows = slice.len() / w;
            compiler.prepare(&edges, super::tiles::Fixed::default(), y0..y0 + rows, w);
            compiler.rows(rows, |y, range, run| {
                for (i, x) in range.enumerate() {
                    slice[y * w + x] = run.at(i);
                }
            });
        },
    );
    mask
}

#[cfg(test)]
mod tests {
    use cherenkov_oracle::metrics::assert_close;

    use super::store_f16;

    /// `store_f16` must produce the same bits as the per-element
    /// `f16::from_f32` it replaces: the corpus stays bit-identical only
    /// if the slice conversion rounds identically in every boundary
    /// class — round-half-to-even ties, subnormals and their rounding
    /// points, the largest finite f16 and the first value that overflows
    /// to infinity, signed zeros, infinities and NaN.
    #[test]
    fn store_f16_matches_per_element_from_f32() {
        let src = [
            // Ties at the f16 mantissa rounding point go to even.
            [
                f32::from_bits(0x3F80_1000), // 1 + 2^-11: tie -> 1.0
                f32::from_bits(0x3F80_3000), // 1 + 3*2^-11: tie -> 1 + 2^-9
                f32::from_bits(0x3F80_1001), // just above a tie -> up
                f32::from_bits(0xBF80_1000), // -(1 + 2^-11): tie -> -1.0
            ],
            // Subnormal values and their rounding boundaries.
            [
                f32::from_bits(0x3380_0000), // 2^-24, smallest subnormal
                f32::from_bits(0xB380_0000), // -2^-24
                f32::from_bits(0x3420_0000), // 2.5*2^-24: tie -> 2*2^-24
                f32::from_bits(0x3300_0000), // 2^-25: tie to even -> +0
            ],
            [
                f32::from_bits(0x2F80_0000), // well below a subnormal -> +0
                f32::from_bits(0x341F_FFFF), // just below the 2.5*2^-24 tie
                f32::from_bits(0x3F80_0000), // 1.0
                f32::from_bits(0xC020_0000), // -2.5
            ],
            // The largest finite f16 and the values around overflow.
            [
                f32::from_bits(0x477F_E000), // 65504, largest finite f16
                f32::from_bits(0x477F_EFFF), // just below overflow -> 65504
                f32::from_bits(0x477F_F000), // 65520 -> +inf
                f32::from_bits(0xC77F_F000), // -65520 -> -inf
            ],
            // Signed zeros, infinities and NaN.
            [
                f32::from_bits(0x0000_0000), // +0
                f32::from_bits(0x8000_0000), // -0
                f32::from_bits(0x7F80_0000), // +inf
                f32::from_bits(0xFF80_0000), // -inf
            ],
            [
                f32::from_bits(0x7FC0_0000), // quiet NaN
                f32::from_bits(0x7F80_0001), // NaN with payload
                f32::from_bits(0x3DCC_CCCD), // 0.1
                f32::from_bits(0x0000_0001), // smallest f32 -> +0
            ],
        ];
        let mut dst = [[half::f16::ZERO; 4]; 6];
        store_f16(&mut dst, &src);
        for (dst_px, src_px) in dst.iter().zip(&src) {
            assert_eq!(
                dst_px.map(half::f16::to_bits),
                src_px.map(half::f16::from_f32).map(half::f16::to_bits),
                "src {src_px:?}"
            );
        }
    }

    #[test]
    fn band_claims_partition_output_across_workers() {
        use super::{AtomicUsize, BandQueue, NonZeroUsize, Ordering};
        use rayon::prelude::*;

        let chunk_len = NonZeroUsize::new(7).unwrap();
        for workers in [1, 2, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            for len in [0usize, 1, 6, 7, 8, 127, 4097] {
                for mode in 0..3 {
                    let selected: Vec<_> = (0..len.div_ceil(chunk_len.get()))
                        .map(|index| match mode {
                            0 => true,
                            1 => index % 2 == 0,
                            _ => false,
                        })
                        .collect();
                    let mut output = vec![usize::MAX; len];
                    let claims: Vec<_> = (0..len.div_ceil(chunk_len.get()))
                        .map(|_| AtomicUsize::new(0))
                        .collect();
                    {
                        let mut region = cherenkov::damage::Region::new((
                            1,
                            u32::try_from(selected.len()).unwrap(),
                        ));
                        for (index, &dirty) in selected.iter().enumerate() {
                            if dirty {
                                region.add(0, u32::try_from(index).unwrap(), 1, 1);
                            }
                        }
                        let queue = BandQueue::new(&mut output, chunk_len, Some(&region));
                        pool.install(|| {
                            (0..workers).into_par_iter().for_each(|_| {
                                while let Some((index, band)) = queue.claim() {
                                    assert_eq!(claims[index].fetch_add(1, Ordering::Relaxed), 0);
                                    for (offset, value) in band.iter_mut().enumerate() {
                                        *value = index * chunk_len.get() + offset;
                                    }
                                }
                            });
                        });
                        assert!(queue.claim().is_none());
                        assert_eq!(
                            queue.next.load(Ordering::Relaxed),
                            selected.iter().filter(|dirty| **dirty).count()
                        );
                    }
                    assert!(
                        claims
                            .iter()
                            .enumerate()
                            .all(|(index, count)| count.load(Ordering::Relaxed)
                                == usize::from(selected[index]))
                    );
                    assert!(output.iter().enumerate().all(|(index, &value)| value
                        == if selected[index / chunk_len] {
                            index
                        } else {
                            usize::MAX
                        }));
                }
            }
        }
    }

    use super::{
        ClipCoverage, ClipRun, Edge, composite_solid, composite_span, convert_span, coverage_mask,
        member, reduce_rows, src_over,
    };
    use crate::render::lower::IRect;
    use cherenkov::{BlendSpace, FillRule};

    /// The long edges of water-rs/waterui#2665 against the independent f64
    /// area of the same polygon: through one accumulator over the whole
    /// height, as glyph masks rasterize, and through the 16-row bands of
    /// a coverage mask, in both directions and under both fill rules.
    #[test]
    fn tall_edges_agree_with_independent_pixel_area() {
        let cases = [
            (
                [(900.0_f32, 0.0_f32), (512.0, 900.0), (900.0, 900.0)],
                (598_u16, 699_u16),
            ),
            (
                [
                    (689.4518, 1.803_737_2),
                    (532.2187, 337.7357),
                    (668.394_17, 2.898_188_6),
                ],
                (534, 332),
            ),
        ];
        let size = 901;
        for (vertices, pixel) in cases {
            let (px, py) = (usize::from(pixel.0), usize::from(pixel.1));
            for reverse in [false, true] {
                let mut reference = cherenkov_oracle::coverage::Coverage::new(1, 1);
                let mut edges = Vec::new();
                for i in 0..vertices.len() {
                    let (mut a, mut b) = (vertices[i], vertices[(i + 1) % vertices.len()]);
                    if reverse {
                        std::mem::swap(&mut a, &mut b);
                    }
                    edges.push(Edge {
                        x0: a.0,
                        y0: a.1,
                        x1: b.0,
                        y1: b.1,
                    });
                    reference.add_line(
                        f64::from(a.0) - f64::from(pixel.0),
                        f64::from(a.1) - f64::from(pixel.1),
                        f64::from(b.0) - f64::from(pixel.0),
                        f64::from(b.1) - f64::from(pixel.1),
                    );
                }
                let expected = reference.finish(cherenkov_scene::FillRule::NonZero)[0];
                for rule in [FillRule::NonZero, FillRule::EvenOdd] {
                    let banded = coverage_mask(&edges, rule, size, size)[py * size + px];
                    {
                        let (route, actual) = ("banded", banded);
                        let actual = f64::from(actual);
                        assert!(
                            (actual - expected).abs() < 0.0002,
                            "{route} {rule:?} reverse={reverse} ({px},{py}): {actual} versus {expected}"
                        );
                    }
                }
            }
        }
    }

    /// Texel `(x, y)` of the source level: every channel varies, alpha
    /// included.
    fn texel(x: u8, y: u8) -> [f32; 4] {
        [
            f32::from(x),
            f32::from(y).mul_add(0.5, 0.25),
            f32::from(x * y),
            f32::from(x + 3 * y).mul_add(0.05, 0.1),
        ]
    }

    /// The mean of the listed source texels.
    fn mean(texels: &[(u8, u8)]) -> [f32; 4] {
        let n = f32::from(u8::try_from(texels.len()).expect("a box holds at most 4 texels"));
        std::array::from_fn(|c| texels.iter().map(|&(x, y)| texel(x, y)[c]).sum::<f32>() / n)
    }

    fn assert_texel(actual: [f32; 4], expected: [f32; 4]) {
        for (a, e) in actual.iter().zip(expected) {
            assert!(
                (a - e).abs() <= 1e-6,
                "texel {actual:?}, expected {expected:?}"
            );
        }
    }

    #[test]
    fn pyramid_partial_boxes_average_the_texels_present() {
        // A 5×5 source level whose rows 2..5 are kept: level rows 1..3,
        // three texels wide.
        let src: Vec<[f32; 4]> = (2..5)
            .flat_map(|y| (0..5).map(move |x| texel(x, y)))
            .collect();
        let mut dst = vec![[0.0; 4]; 2 * 3];
        reduce_rows(&src, 5, (2, 5), (1, 3), &mut dst);
        // A full box.
        assert_texel(dst[0], mean(&[(0, 2), (1, 2), (0, 3), (1, 3)]));
        // The right edge's partial box: column 4 alone, two rows.
        assert_texel(dst[2], mean(&[(4, 2), (4, 3)]));
        // The bottom edge's partial box: row 4 alone, two columns.
        assert_texel(dst[4], mean(&[(2, 4), (3, 4)]));
        // The corner: the single texel present.
        assert_texel(dst[5], texel(4, 4));
    }

    /// The Gaussian reduction weights `2x − 2 ..= 2x + 3` by `2r − 2 ..=
    /// 2r + 3` with `[1, 5, 10, 10, 5, 1] / 32`, indices clamped to the
    /// grid — checked against the footprint written out per texel.
    #[test]
    fn gaussian_pyramid_weights_a_clamped_six_by_six_footprint() {
        // A 5×5 source level, all rows kept (a Gaussian level row `r`
        // reads rows `2r − 2 ..= 2r + 3`): level rows 1..3.
        let src: Vec<[f32; 4]> = (0..5)
            .flat_map(|y| (0..5).map(move |x| texel(x, y)))
            .collect();
        let mut dst = vec![[0.0; 4]; 2 * 3];
        super::reduce_rows_gaussian(&src, 5, (0, 0, 5), (1, 3), &mut dst);
        let weight = |a: usize| [1.0_f32, 5.0, 10.0, 10.0, 5.0, 1.0][a] / 32.0;
        for (r, x) in [(1_usize, 0_usize), (1, 1), (1, 2), (2, 0), (2, 1), (2, 2)] {
            let mut expected = [0.0_f32; 4];
            for b in 0..6 {
                for a in 0..6 {
                    let tx = u8::try_from((2 * x + a).saturating_sub(2).min(4)).expect("clamped");
                    let ty = u8::try_from((2 * r + b).saturating_sub(2).min(4)).expect("clamped");
                    for (e, v) in expected.iter_mut().zip(texel(tx, ty)) {
                        *e = f32::mul_add(weight(a) * weight(b), v, *e);
                    }
                }
            }
            // f32 sums of up to 36 weighted terms of magnitude ≤ 16:
            // a relative tolerance of 1e-5 sits far above the rounding.
            for (a, e) in dst[(r - 1) * 3 + x].iter().zip(expected) {
                assert!(
                    (a - e).abs() <= 1e-5 * e.abs().max(1.0),
                    "texel ({x}, {r}): {a}, expected {e}"
                );
            }
        }
    }

    /// `composite_span` and `composite_solid` produce the scalar
    /// per-pixel expression — `(src * cov) * cc`, `member`,
    /// `src + dst * (1 − src.a)`, `cc <= 0` untouched — over run lengths
    /// 0–67 and start offsets 0–7, both storage spaces, no clip / partial
    /// rect clip / coverage clip / full rect clip, mixed and all-full
    /// coverage rows, and opaque, translucent, extended-range,
    /// transparent and signed-zero sources, under the detected level and
    /// the fallback token, to within `assert_close`.
    #[expect(
        clippy::too_many_lines,
        reason = "one matrix over spaces, clips and run shapes"
    )]
    #[test]
    fn span_kernels_match_scalar_expression() {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            clippy::cast_possible_wrap,
            reason = "test pattern indices and coverage fractions are small"
        )]
        #[expect(
            clippy::too_many_lines,
            reason = "one matrix over spaces, clips and run shapes"
        )]
        fn check<S: fearless_simd::Simd>(simd: S) {
            let colors: &[[f32; 4]] = &[
                [0.2, 0.5, 0.9, 1.0],   // opaque
                [0.2, 0.5, 0.9, 0.6],   // translucent
                [1.4, -0.3, 0.9, 1.2],  // extended range
                [0.0, 0.0, 0.0, 0.0],   // transparent
                [-0.0, 0.0, -0.0, 1.0], // signed zero
            ];
            for space in [BlendSpace::Linear, BlendSpace::SrgbEncoded] {
                for clip_kind in 0..4u8 {
                    for cov_kind in 0..2u8 {
                        for &color in colors {
                            for x0 in 0..=7usize {
                                for len in 0..=67usize {
                                    let w = x0 + len + 8;
                                    let py = 1usize;
                                    let mut cells = vec![0.0; w];
                                    for (i, cell) in cells[x0..x0 + len].iter_mut().enumerate() {
                                        *cell = match (i + x0) % 4 {
                                            0 => 0.25,
                                            1 => 1.0,
                                            2 => 0.0,
                                            _ => 0.5,
                                        };
                                    }
                                    let mask = match clip_kind {
                                        1 => Some(ClipCoverage::Rect(IRect {
                                            x0: (x0 + 2) as i32,
                                            y0: 0,
                                            x1: (x0 + 5) as i32,
                                            y1: 4,
                                        })),
                                        2 => Some(ClipCoverage::Samples {
                                            cells: &cells,
                                            top: py,
                                        }),
                                        3 => Some(ClipCoverage::Rect(IRect {
                                            x0: 0,
                                            y0: 0,
                                            x1: (x0 + len) as i32,
                                            y1: 4,
                                        })),
                                        _ => None,
                                    };
                                    let clip = ClipRun::new(mask.as_ref(), w, x0, py);
                                    let cov: Vec<f32> = if cov_kind == 1 {
                                        vec![1.0; len]
                                    } else {
                                        (0..len)
                                            .map(|i| match (i + x0) % 7 {
                                                0 => 0.0,
                                                1 | 3 | 5 => 1.0,
                                                2 => 0.35,
                                                4 => 0.5,
                                                _ => 0.75,
                                            })
                                            .collect()
                                    };
                                    let dst0: Vec<[f32; 4]> = (0..len)
                                        .map(|i| {
                                            [
                                                (i % 5) as f32 / 10.0,
                                                if i == 1 { -0.0 } else { (i % 3) as f32 / 10.0 },
                                                (i % 7) as f32 / 10.0,
                                                0.5,
                                            ]
                                        })
                                        .collect();
                                    let expect = |src: &[[f32; 4]]| -> Vec<[f32; 4]> {
                                        (0..len)
                                            .map(|i| {
                                                let cc = clip.at(i);
                                                if cc <= 0.0 {
                                                    return dst0[i];
                                                }
                                                src_over(
                                                    dst0[i],
                                                    member(
                                                        simd,
                                                        src[i].map(|v| v * cov[i] * cc),
                                                        space,
                                                    ),
                                                )
                                            })
                                            .collect()
                                    };
                                    let mut dst = dst0.clone();
                                    composite_solid(
                                        simd,
                                        &mut dst,
                                        cov.as_slice(),
                                        clip,
                                        color,
                                        space,
                                    );
                                    let expected = expect(&vec![color; len]);
                                    for (actual, want) in dst.iter().zip(&expected) {
                                        assert_close(actual, want);
                                    }
                                    let src: Vec<[f32; 4]> = (0..len)
                                        .map(|i| {
                                            color.map(|v| {
                                                v * (0.25 + 0.75 * ((i * 5 + x0) % 9) as f32 / 8.0)
                                            })
                                        })
                                        .collect();
                                    let mut dst = dst0.clone();
                                    composite_span(
                                        simd,
                                        &mut dst,
                                        &src,
                                        cov.as_slice(),
                                        clip,
                                        space,
                                    );
                                    let expected = expect(&src);
                                    for (actual, want) in dst.iter().zip(&expected) {
                                        assert_close(actual, want);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        cherenkov_simd::dispatch!(cherenkov_simd::detect(), simd => check(simd));
        check(fearless_simd::Fallback::new());
    }

    /// `convert_span` is filtrate-core's scalar `to_srgb`/`from_srgb` per
    /// pixel, to within `assert_close`,
    /// in both directions and as the identity, over run lengths 0–67 and every
    /// start offset, on finite, negative, HDR, transparent and
    /// signed-zero values, under the detected level and the fallback
    /// token.
    #[test]
    fn convert_span_matches_filtrate() {
        fn reference(pixel: [f32; 4], from: BlendSpace, to: BlendSpace) -> [f32; 4] {
            let mut pixel = [pixel];
            if from != to {
                if to == BlendSpace::SrgbEncoded {
                    filtrate_core::space::to_srgb(&mut pixel);
                } else {
                    filtrate_core::space::from_srgb(&mut pixel);
                }
            }
            pixel[0]
        }
        fn check<S: fearless_simd::Simd>(simd: S) {
            let seeds: &[[f32; 4]] = &[
                [0.2, 0.4, 0.6, 0.8],
                [1.4, -0.3, 0.9, 1.2],
                [0.0, 0.0, 0.0, 0.0],
                [-0.0, 0.0, -0.0, 1.0],
                [0.05, 0.15, 0.25, 0.35],
            ];
            let spaces = [
                (BlendSpace::Linear, BlendSpace::SrgbEncoded),
                (BlendSpace::SrgbEncoded, BlendSpace::Linear),
                (BlendSpace::Linear, BlendSpace::Linear),
                (BlendSpace::SrgbEncoded, BlendSpace::SrgbEncoded),
            ];
            for (from, to) in spaces {
                for &pixel in seeds {
                    let mut out = [pixel; 17];
                    convert_span(simd, &mut out, from, to);
                    let expected = reference(pixel, from, to);
                    for actual in out {
                        assert_close(&actual, &expected);
                    }
                }
                for x0 in 0..=7usize {
                    for len in 0..=67usize {
                        let pixels: Vec<[f32; 4]> =
                            (0..len).map(|i| seeds[(i + x0) % seeds.len()]).collect();
                        let expected: Vec<[f32; 4]> =
                            pixels.iter().map(|&p| reference(p, from, to)).collect();
                        let mut out = pixels;
                        convert_span(simd, &mut out, from, to);
                        for (actual, want) in out.iter().zip(&expected) {
                            assert_close(actual, want);
                        }
                    }
                }
            }
        }
        cherenkov_simd::dispatch!(cherenkov_simd::detect(), simd => check(simd));
        check(fearless_simd::Fallback::new());
    }
}
