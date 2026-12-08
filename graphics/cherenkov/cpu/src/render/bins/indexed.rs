//! Whole-frame bins for desktop and mobile rasterization.

use super::{item_cols, item_rows};
use crate::render::lower::Item;
use crate::render::raster::BAND_H;
use std::ops::Range;

pub type SelectionBuffer = Vec<usize>;
pub type Selection<'a> = std::iter::Copied<std::slice::Iter<'a, usize>>;

/// The bands a row range `[y0, y1)` reaches: `[y0/BAND_H, ⌈y1/BAND_H⌉)`
/// clipped to `0..bands`. `y0`/`y1` are already clamped to the surface,
/// so the conversions cannot overflow.
fn rows_bands((y0, y1): (usize, usize), bands: usize) -> Range<usize> {
    if y0 >= y1 {
        return 0..0;
    }
    (y0 / BAND_H).min(bands)..y1.div_ceil(BAND_H).min(bands)
}

const BAND_DIRECT_F16: u8 = 1 << 0;
const BAND_GLYPH_ONLY: u8 = 1 << 1;
const BAND_HAS_LONG_POLY: u8 = 1 << 2;
const BAND_HAS_OCCLUDER: u8 = 1 << 3;
/// Upper 4 bits of `band_flags[b]` hold saturating glyph-run work units (`0..=15`)
/// without adding per-band storage to `FrameIndex`.
const BAND_GLYPH_SHIFT: u8 = 4;
const BAND_GLYPH_MAX: u8 = 15;
const BAND_FLAG_MASK: u8 = (1 << BAND_GLYPH_SHIFT) - 1;

/// True iff `color` is finite and comfortably within `f16` normal range with
/// unit-interval alpha, so direct `f16` blending matches `f32` band shading.
#[inline]
fn f16_safe_color(color: [f32; 4]) -> bool {
    color.iter().all(|v| v.is_finite() && v.abs() <= 64.0) && color[3] >= 0.0 && color[3] <= 1.0
}

/// Per-band item bins, rebuilt in renderer-owned reusable storage.
#[derive(Default)]
pub struct FrameIndex {
    /// The surface's band count: `⌈h / BAND_H⌉`.
    bands: usize,
    /// Band prefix offsets into `item_pool`; `bands + 1` entries.
    item_off: Vec<usize>,
    /// Original item indices per band, ascending.
    item_pool: Vec<usize>,
    /// The shared count buffer: all-zero at every rebuild boundary —
    /// counting writes it up, the scatter reads it back down to zero,
    /// so it never needs a clearing pass.
    counts: Vec<usize>,
    /// Conservative horizontal `[x0, x1)` active pixel extent and 16-bit
    /// band-local active row bitmask per band.
    band_x: Vec<(u16, u16, u16)>,
    /// Per-band capability/complexity flags (`BAND_DIRECT_F16`, `BAND_GLYPH_ONLY`,
    /// `BAND_HAS_LONG_POLY`).
    band_flags: Vec<u8>,
    /// Coarse work estimate across all bands, used to size parallel task count
    /// and batch claims so light frames avoid excessive thread synchronization.
    frame_work: usize,
    verticals: Option<[usize; 2]>,
}

impl FrameIndex {
    /// Vertical scratch bound for draws; sloped-only draws still need rows.
    pub fn coverage_capacity(&self, windowed: bool) -> Option<usize> {
        self.verticals.map(|counts| counts[usize::from(windowed)])
    }

    /// Rebuilds the bins for `items` over the band grid of a `w × h`
    /// surface. Called once per `render_bands*` before the parallel
    /// band pass reads the tables.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "surface widths fit u16 (MAX_SURFACE <= 16384); single pass counts, classifies and scatters"
    )]
    pub fn rebuild(&mut self, items: &[Item], w: usize, h: usize) {
        let bands = h.div_ceil(BAND_H);
        self.bands = bands;
        debug_assert!(self.counts.iter().all(|&c| c == 0));
        // `counts` keeps its high-water length — `counts[..bands]` is
        // the active prefix and all-zero on entry (the tail stayed
        // zero from the last scatter).
        self.counts.resize(self.counts.len().max(bands), 0);
        self.band_x.resize(bands, (u16::MAX, 0, 0));
        self.band_x[..bands].fill((u16::MAX, 0, 0));
        self.band_flags
            .resize(bands, BAND_DIRECT_F16 | BAND_GLYPH_ONLY);
        self.band_flags[..bands].fill(BAND_DIRECT_F16 | BAND_GLYPH_ONLY);
        self.verticals = None;
        // One item walk: per-band counts, horizontal bounds, row masks, flags, and vertical scratch bounds.
        for item in items {
            let (ry0, ry1) = item_rows(item, h);
            let range = rows_bands((ry0, ry1), bands);
            if !range.is_empty() {
                let (cx0, cx1) = item_cols(item, w);
                let (x0, x1) = (
                    cx0.min(u16::MAX as usize) as u16,
                    cx1.min(u16::MAX as usize) as u16,
                );
                let (direct_f16, solid_glyph, long_poly, has_occluder, glyph_work) = match item {
                    Item::Glyph {
                        paint: crate::render::paint::PaintData::Solid(c),
                        clip,
                        ..
                    } if matches!(
                        clip.as_deref(),
                        None | Some(crate::render::lower::ClipMask::Rect(_))
                    ) && f16_safe_color(*c) =>
                    {
                        (true, true, false, false, 0u8)
                    }
                    Item::GlyphRun {
                        glyphs,
                        paint: crate::render::paint::PaintData::Solid(c),
                        clip,
                        ..
                    } if matches!(
                        clip.as_deref(),
                        None | Some(crate::render::lower::ClipMask::Rect(_))
                    ) && f16_safe_color(*c) =>
                    {
                        // A single `GlyphRun` consolidates an entire shaped line or
                        // paragraph; account for its per-band glyph density in the
                        // upper 4 bits of `band_flags` so glyph-heavy frames still
                        // fan out across workers.
                        let span_bands = range.len().max(1);
                        let gw = glyphs
                            .len()
                            .div_ceil(span_bands)
                            .min(usize::from(BAND_GLYPH_MAX))
                            as u8;
                        (true, true, false, false, gw)
                    }
                    Item::Rect {
                        paint: crate::render::paint::PaintData::Solid(c),
                        clip,
                        ..
                    } if matches!(
                        clip.as_deref(),
                        None | Some(crate::render::lower::ClipMask::Rect(_))
                    ) && f16_safe_color(*c) =>
                    {
                        #[expect(
                            clippy::float_cmp,
                            reason = "exact 1.0 identifies opaque fills for band occlusion"
                        )]
                        let wide_opaque = c[3] == 1.0 && cx1.saturating_sub(cx0) * 4 >= w;
                        (true, false, false, wide_opaque, 0u8)
                    }
                    Item::Draw {
                        edges,
                        paint: crate::render::paint::PaintData::Solid(c),
                        clip,
                        ..
                    } if matches!(
                        clip.as_deref(),
                        None | Some(crate::render::lower::ClipMask::Rect(_))
                    ) && f16_safe_color(*c)
                        && edges.vertical_capacity(false) <= 256 =>
                    {
                        (true, false, false, false, 0u8)
                    }
                    Item::RoundedRect { color, clip, .. }
                        if matches!(
                            clip.as_deref(),
                            None | Some(crate::render::lower::ClipMask::Rect(_))
                        ) && f16_safe_color(*color) =>
                    {
                        #[expect(
                            clippy::float_cmp,
                            reason = "exact 1.0 identifies opaque rounded cards for band occlusion"
                        )]
                        let opaque = color[3] == 1.0;
                        (true, false, false, opaque, 0u8)
                    }
                    Item::Ellipse { color, clip, .. }
                    | Item::Capsule { color, clip, .. }
                    | Item::ConvexPoly { color, clip, .. }
                    | Item::Polyline { color, clip, .. }
                    | Item::Shadow { color, clip, .. }
                        if matches!(
                            clip.as_deref(),
                            None | Some(crate::render::lower::ClipMask::Rect(_))
                        ) && f16_safe_color(*color) =>
                    {
                        (true, false, false, false, 0u8)
                    }
                    Item::LongPolyline { color, clip, .. }
                        if matches!(
                            clip.as_deref(),
                            None | Some(crate::render::lower::ClipMask::Rect(_))
                        ) && f16_safe_color(*color) =>
                    {
                        (true, false, true, false, 0u8)
                    }
                    _ => (false, false, false, false, 0u8),
                };
                let clear_mask = (u8::from(!direct_f16) * BAND_DIRECT_F16)
                    | (u8::from(!solid_glyph) * BAND_GLYPH_ONLY);
                let set_mask = (u8::from(long_poly) * BAND_HAS_LONG_POLY)
                    | (u8::from(has_occluder) * BAND_HAS_OCCLUDER);
                for b in range {
                    self.counts[b] += 1;
                    let cur = self.band_flags[b];
                    let bits = (cur & BAND_FLAG_MASK & !clear_mask) | set_mask;
                    let gw = (cur >> BAND_GLYPH_SHIFT)
                        .saturating_add(glyph_work)
                        .min(BAND_GLYPH_MAX);
                    self.band_flags[b] = bits | (gw << BAND_GLYPH_SHIFT);
                    if x0 < x1 {
                        let by0 = b * BAND_H;
                        let r0 = ry0.saturating_sub(by0).min(BAND_H);
                        let r1 = ry1.saturating_sub(by0).min(BAND_H);
                        let rmask = ((1u32 << r1) - (1u32 << r0)) as u16;
                        let bx = &mut self.band_x[b];
                        bx.0 = bx.0.min(x0);
                        bx.1 = bx.1.max(x1);
                        bx.2 |= rmask;
                    }
                }
            }
            if let Item::Draw { edges, .. } = item {
                let verticals = self.verticals.get_or_insert([0; 2]);
                verticals[0] = verticals[0].max(edges.vertical_capacity(false));
                verticals[1] = verticals[1].max(edges.vertical_capacity(true));
            }
        }
        // Prefix sums over the active prefix: read `counts`, write
        // `item_off` — no clearing pass.
        self.item_off.resize(bands + 1, 0);
        self.item_off[0] = 0;
        let mut total = 0;
        let mut work = 0usize;
        for (b, &c) in self.counts[..bands].iter().enumerate() {
            total += c;
            self.item_off[b + 1] = total;
            let flags = self.band_flags[b];
            let glyph_w = usize::from(flags >> BAND_GLYPH_SHIFT);
            work += if c == 0 {
                1
            } else if (flags & BAND_GLYPH_ONLY) != 0 {
                1 + glyph_w.max(c / 16)
            } else if (flags & BAND_DIRECT_F16) != 0 {
                3 + c + glyph_w / 4 + usize::from((flags & BAND_HAS_LONG_POLY) != 0) * 6
            } else {
                16 + c * 4 + glyph_w / 4
            };
        }
        self.frame_work = work;
        self.item_pool.resize(total, 0);
        // Scatter at `item_off[b+1] − counts[b]` — the band's end minus
        // its remaining count — filling each slice forward from its
        // start in original order. Every counted reference lands
        // exactly once, so `counts` returns to all-zero by construction.
        for (i, item) in items.iter().enumerate() {
            for b in rows_bands(item_rows(item, h), bands) {
                self.item_pool[self.item_off[b + 1] - self.counts[b]] = i;
                self.counts[b] -= 1;
            }
        }
    }

    /// Coarse frame-wide shading work estimate across all bands.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the streaming strategy returns None for the same interface"
    )]
    pub const fn frame_work(&self) -> Option<usize> {
        Some(self.frame_work)
    }

    /// Shading work weight for a single band `b`, matching [`Self::frame_work`].
    pub fn band_work(&self, b: usize) -> usize {
        let c = self.item_off[b + 1] - self.item_off[b];
        let flags = self.band_flags[b];
        let glyph_w = usize::from(flags >> BAND_GLYPH_SHIFT);
        if c == 0 {
            1
        } else if (flags & BAND_GLYPH_ONLY) != 0 {
            1 + glyph_w.max(c / 16)
        } else if (flags & BAND_DIRECT_F16) != 0 {
            3 + c + glyph_w / 4 + usize::from((flags & BAND_HAS_LONG_POLY) != 0) * 6
        } else {
            16 + c * 4 + glyph_w / 4
        }
    }

    /// Conservative active horizontal pixel range `[x0, x1)` for band `b`.
    /// Returns `(0, 0)` when no item writes pixels in band `b`.
    pub fn band_x_bounds(&self, b: usize, w: usize) -> (usize, usize) {
        let (x0, x1, _) = self.band_x[b];
        if x0 >= x1 {
            (0, 0)
        } else {
            (usize::from(x0).min(w), usize::from(x1).min(w))
        }
    }

    /// 16-bit band-local active row bitmask for band `b`.
    pub fn band_row_mask(&self, b: usize) -> u16 {
        self.band_x[b].2
    }

    /// True iff every item touching band `b` can shade directly into linear `f16`
    /// storage without an intermediate `f32` band buffer or `store_f16` pass.
    pub fn band_is_direct_f16(&self, b: usize) -> bool {
        (self.band_flags[b] & BAND_DIRECT_F16) != 0 && self.item_off[b] < self.item_off[b + 1]
    }

    /// True iff every item touching band `b` is a solid-colour direct-`f16` glyph
    /// or glyph run (with optional rect clip).
    pub fn band_is_glyph_only(&self, b: usize) -> bool {
        (self.band_flags[b] & (BAND_DIRECT_F16 | BAND_GLYPH_ONLY))
            == (BAND_DIRECT_F16 | BAND_GLYPH_ONLY)
            && self.item_off[b] < self.item_off[b + 1]
    }

    /// True iff band `b` contains an opaque solid rounded card or wide solid rect
    /// worth checking for clear-skipping, shadow occlusion, and `GlyphLut` fast paths.
    pub fn band_has_occluder(&self, b: usize) -> bool {
        (self.band_flags[b] & BAND_HAS_OCCLUDER) != 0
    }

    /// The original item indices to run for band `b`: every structural
    /// item and the draws reaching it, in item order.
    fn band(&self, b: usize) -> &[usize] {
        &self.item_pool[self.item_off[b]..self.item_off[b + 1]]
    }

    /// The union of item indices in `range` over the bands covering
    /// device rows `rows` — deduplicated, in item order — appended to
    /// `out`. Structural items in `range` are always included.
    pub fn query_items(&self, range: Range<usize>, rows: (usize, usize), out: &mut Vec<usize>) {
        let start = out.len();
        for b in rows_bands(rows, self.bands) {
            out.extend(self.band(b).iter().copied().filter(|&i| range.contains(&i)));
        }
        let tail = {
            let slice = &mut out[start..];
            slice.sort_unstable();
            let mut w = 0;
            for r in 1..slice.len() {
                if slice[r] != slice[w] {
                    w += 1;
                    slice[w] = slice[r];
                }
            }
            usize::from(!slice.is_empty()) + w
        };
        out.truncate(start + tail);
    }

    pub fn band_is_empty(&self, b: usize, _items: &[Item]) -> bool {
        self.item_off[b] == self.item_off[b + 1]
    }

    pub fn items<'a>(&'a self, b: usize, _items: &'a [Item]) -> Selection<'a> {
        self.band(b).iter().copied()
    }

    pub fn items_after<'a>(&'a self, b: usize, _items: &'a [Item], start: usize) -> Selection<'a> {
        let all = self.band(b);
        all[all.partition_point(|&i| i < start)..].iter().copied()
    }

    #[expect(
        clippy::unused_self,
        reason = "the streaming strategy reads surface height for this selection"
    )]
    pub fn selected<'a>(&self, buffer: &'a SelectionBuffer, _items: &'a [Item]) -> Selection<'a> {
        buffer.iter().copied()
    }

    pub const fn heap_bytes(&self) -> u64 {
        ((self.item_off.capacity() + self.item_pool.capacity() + self.counts.capacity())
            * size_of::<usize>()
            + self.band_x.capacity() * size_of::<(u16, u16, u16)>()
            + self.band_flags.capacity()) as u64
    }
}
