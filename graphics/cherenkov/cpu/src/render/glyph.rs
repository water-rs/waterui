//! The glyph mask cache and mask rasterization.

use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use cherenkov::GlyphRun;
use cherenkov::kurbo::{Affine, PathEl, Point, Vec2};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHasher};
use skrifa::MetadataProvider;
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::TableProvider;
use skrifa::raw::types::F2Dot14;

use crate::render::coverage::{Compiler, Run};
use crate::render::lower::GlyphReq;
use crate::render::raster::{BAND_H, Edge};
use crate::render::tiles::{Boundary, IntegerEdge};
use crate::render::topology::Sweep;
use cherenkov::{FontData, RenderError};

/// A glyph cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    /// The engine font id.
    font: u64,
    /// The glyph index.
    glyph: u32,
    /// `(size * 64).round()` — 1/64th-pixel size granularity.
    size_bits: u32,
    /// Exact subpixel position: `f32` bits of `fx` | `f32` bits of `fy`.
    subpixel: u64,
    /// f32 bits of the device transform's 2x2.
    matrix: [u32; 4],
    /// Hash of the run's variation coordinates.
    coords_hash: u64,
}

/// A rasterized coverage mask: `w * h` cells anchored at `left`/`top`
/// relative to the glyph's integer device origin, stored as compact 8-bit
/// coverage (`0..=255` mapping linearly to `0.0..=1.0`).
#[derive(Debug)]
pub struct GlyphMask {
    /// Mask's left edge offset from the integer origin.
    pub left: i32,
    /// Mask's top edge offset from the integer origin.
    pub top: i32,
    /// Mask width in cells.
    pub w: u32,
    /// Mask height in cells.
    pub h: u32,
    /// Coverage, `w * h` cells.
    pub cov: Box<[u8]>,
}

/// A resolved glyph mask awaiting the band pass.
pub type GlyphSlot = Arc<OnceLock<Arc<GlyphMask>>>;

/// Reference to a glyph mask: resolved directly on cache hit without
/// `OnceLock` allocation, or populated asynchronously during `resolve_glyphs`.
#[derive(Clone, Debug)]
pub enum GlyphMaskRef {
    /// Already present in [`GlyphCache`] during lowering.
    Ready(Arc<GlyphMask>),
    /// Miss queued for parallel rasterization before the band pass.
    Pending(GlyphSlot),
}

impl GlyphMaskRef {
    /// Returns the resolved mask if available.
    #[inline]
    pub fn get(&self) -> Option<&Arc<GlyphMask>> {
        match self {
            Self::Ready(mask) => Some(mask),
            Self::Pending(slot) => slot.get(),
        }
    }
}

/// Per-run strike identity shared by all glyphs in a [`GlyphRun`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StrikeKey {
    font: u64,
    size_bits: u32,
    matrix: [u32; 4],
    coords_hash: u64,
}

/// Slots per immutable glyph-mask slab (`2048` holds typical multi-script
/// glyph caches in one slab without reallocations on incremental misses).
const SLAB_SHIFT: u32 = 11;
const SLAB_LEN: usize = 1 << SLAB_SHIFT;
const SLAB_MASK: usize = SLAB_LEN - 1;
const MAX_STRIKE_ID: u32 = (1 << 28) - 1;

type GlyphSlab = Arc<[OnceLock<Arc<GlyphMask>>]>;

#[derive(Debug)]
enum GlyphMaskTable {
    /// Common case: all cached slots fit in the first 2048-entry slab.
    Single(GlyphSlab),
    /// Multi-slab table for large caches (> 2048 cached glyph/subpixel masks).
    Multi(Box<[GlyphSlab]>),
}

/// Shared mask table across cached glyph strikes (8-byte thin `Arc` handle).
/// Backed by immutable slabs populated via `OnceLock`, so incremental glyph
/// cache inserts never clone an active run's mask table.
#[derive(Clone, Debug)]
pub struct StrikeMasks(Arc<GlyphMaskTable>);

impl StrikeMasks {
    fn single(slab: GlyphSlab) -> Self {
        Self(Arc::new(GlyphMaskTable::Single(slab)))
    }

    fn multi(slabs: &[GlyphSlab]) -> Self {
        Self(Arc::new(GlyphMaskTable::Multi(slabs.into())))
    }

    /// Returns the resolved glyph mask stored at `slot`.
    #[inline]
    pub fn get(&self, slot: u32) -> &Arc<GlyphMask> {
        let idx = slot as usize;
        match self.0.as_ref() {
            GlyphMaskTable::Single(slab) => slab[idx]
                .get()
                .expect("placed glyph slot was populated before rendering"),
            GlyphMaskTable::Multi(slabs) => slabs[idx >> SLAB_SHIFT][idx & SLAB_MASK]
                .get()
                .expect("placed glyph slot was populated before rendering"),
        }
    }
}

/// Compact inline mask metrics stored beside a cache slot so glyph-run
/// lowering computes tight bounding boxes without chasing `Arc<GlyphMask>`.
/// `w == u16::MAX` marks a rare oversized glyph whose metrics live in the slab.
#[derive(Clone, Copy, Debug)]
struct CachedGlyphMeta {
    slot: u32,
    left: i16,
    top: i16,
    w: u16,
    h: u16,
}

impl CachedGlyphMeta {
    #[inline]
    fn from_mask(slot: u32, mask: &GlyphMask) -> Self {
        if let (Ok(left), Ok(top), Ok(w), Ok(h)) = (
            i16::try_from(mask.left),
            i16::try_from(mask.top),
            u16::try_from(mask.w),
            u16::try_from(mask.h),
        ) && w != u16::MAX
        {
            Self {
                slot,
                left,
                top,
                w,
                h,
            }
        } else {
            Self {
                slot,
                left: 0,
                top: 0,
                w: u16::MAX,
                h: 0,
            }
        }
    }
}

/// Packs `(strike_id, glyph_id, subpixel_idx)` into one `u64` lookup key
/// (28-bit `strike_id`, 32-bit `glyph_id`, 4-bit `subpixel_idx`).
#[inline]
const fn cache_entry_key(strike_id: u32, glyph: u32, sub_idx: u8) -> u64 {
    ((strike_id as u64) << 36) | ((glyph as u64) << 4) | ((sub_idx & 15) as u64)
}

/// Decodes a quantized subpixel pair bit pattern into its 4-bit index (`0..16`).
#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "quantized subpixel fractions are 0.0, 0.25, 0.5, or 0.75"
)]
fn subpixel_bits_to_idx(subpixel_bits: u64) -> u8 {
    let fx = f32::from_bits(subpixel_bits as u32);
    let fy = f32::from_bits((subpixel_bits >> 32) as u32);
    let sx = ((fx * 4.0) as u8) & 3;
    let sy = ((fy * 4.0) as u8) & 3;
    sx | (sy << 2)
}

fn new_glyph_slab() -> GlyphSlab {
    (0..SLAB_LEN).map(|_| OnceLock::new()).collect()
}

/// The glyph mask cache: maps each per-run [`StrikeKey`] to a dense `strike_id`
/// and stores all glyph metadata in one flat `u64`-keyed table backed by
/// immutable `OnceLock` mask slabs, plus byte accounting against the CPU budget.
#[derive(Default)]
pub struct GlyphCache {
    strikes: FxHashMap<StrikeKey, u32>,
    index: FxHashMap<u64, CachedGlyphMeta>,
    slabs: Vec<GlyphSlab>,
    masks: Option<StrikeMasks>,
    len: u32,
    next_strike: u32,
    bytes: u64,
    budget: u64,
}

impl GlyphCache {
    /// An empty cache bounded by `budget` bytes.
    pub fn new(budget: u64) -> Self {
        Self {
            strikes: FxHashMap::with_capacity_and_hasher(64, FxBuildHasher),
            index: FxHashMap::default(),
            slabs: Vec::new(),
            masks: None,
            len: 0,
            next_strike: 0,
            bytes: 0,
            budget,
        }
    }

    #[inline]
    fn mask_at(&self, slot: u32) -> &Arc<GlyphMask> {
        let idx = slot as usize;
        self.slabs[idx >> SLAB_SHIFT][idx & SLAB_MASK]
            .get()
            .expect("cached glyph slot was populated on insert")
    }

    /// A cached mask, if present.
    pub fn get(&self, key: &GlyphKey) -> Option<Arc<GlyphMask>> {
        let &strike_id = self.strikes.get(&key.strike())?;
        let &meta = self.index.get(&cache_entry_key(
            strike_id,
            key.glyph,
            subpixel_bits_to_idx(key.subpixel),
        ))?;
        Some(Arc::clone(self.mask_at(meta.slot)))
    }

    /// Returns the dense per-run `strike_id`, if any glyph of this strike is cached.
    #[inline]
    pub fn strike_id(&self, key: &GlyphKey) -> Option<u32> {
        self.strikes.get(&key.strike()).copied()
    }

    /// Looks up `(strike_id, glyph_id, subpixel_idx)` returning `(slot, left, top, w, h)`
    /// without dereferencing `Arc<GlyphMask>` on the common path.
    #[inline]
    pub fn get_meta(
        &self,
        strike_id: u32,
        glyph: u32,
        sub_idx: u8,
    ) -> Option<(u32, i32, i32, u32, u32)> {
        let &meta = self
            .index
            .get(&cache_entry_key(strike_id, glyph, sub_idx))?;
        if meta.w == u16::MAX {
            let mask = self.mask_at(meta.slot);
            Some((meta.slot, mask.left, mask.top, mask.w, mask.h))
        } else {
            Some((
                meta.slot,
                i32::from(meta.left),
                i32::from(meta.top),
                u32::from(meta.w),
                u32::from(meta.h),
            ))
        }
    }

    /// Clones the shared mask table reference for an [`Item::GlyphRun`].
    #[inline]
    pub fn masks(&self) -> StrikeMasks {
        self.masks
            .as_ref()
            .expect("ready glyphs exist only after cache population")
            .clone()
    }

    /// Current cached bytes.
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Resize the cache allowance after registered image residency changes.
    pub fn set_budget(&mut self, budget: u64) {
        self.budget = budget;
        if self.bytes > budget {
            self.clear();
        }
    }

    /// Drops every cached mask (`Trim(Critical)` or an over-budget
    /// batch insert, like the GPU atlas's flush-everything policy).
    pub fn clear(&mut self) {
        self.strikes.clear();
        self.index.clear();
        self.slabs.clear();
        self.masks = None;
        self.len = 0;
        self.next_strike = 0;
        self.bytes = 0;
    }

    /// Inserts `masks` (one `(key, mask)` pair per missing request).
    /// When the batch would push the cache over budget, everything is
    /// evicted first.
    pub fn insert_batch(&mut self, masks: Vec<(GlyphKey, Arc<GlyphMask>)>) {
        for (key, mask) in masks {
            let strike_key = key.strike();
            let sub_idx = subpixel_bits_to_idx(key.subpixel);
            if let Some(&strike_id) = self.strikes.get(&strike_key)
                && self
                    .index
                    .contains_key(&cache_entry_key(strike_id, key.glyph, sub_idx))
            {
                continue;
            }
            let bytes = u64::from(mask.w) * u64::from(mask.h);
            if bytes > self.budget {
                continue;
            }
            if bytes > self.budget.saturating_sub(self.bytes) || self.next_strike >= MAX_STRIKE_ID {
                self.clear();
            }
            self.bytes += bytes;
            let strike_id = *self.strikes.entry(strike_key).or_insert_with(|| {
                let id = self.next_strike;
                self.next_strike += 1;
                id
            });
            let slot = self.len;
            let idx = slot as usize;
            let slab_idx = idx >> SLAB_SHIFT;
            if slab_idx >= self.slabs.len() {
                let slab = new_glyph_slab();
                self.slabs.push(Arc::clone(&slab));
                self.masks = Some(if self.slabs.len() == 1 {
                    StrikeMasks::single(slab)
                } else {
                    StrikeMasks::multi(&self.slabs)
                });
            }
            let meta = CachedGlyphMeta::from_mask(slot, &mask);
            let _ = self.slabs[slab_idx][idx & SLAB_MASK].set(mask);
            self.index
                .insert(cache_entry_key(strike_id, key.glyph, sub_idx), meta);
            self.len = slot + 1;
        }
    }
}

/// One glyph's unhinted outline in font units, or `None` when the font
/// has no outline for `id`.
pub fn outline(
    outlines: &skrifa::outline::OutlineGlyphCollection<'_>,
    coords: &[F2Dot14],
    id: u32,
) -> Result<Option<kurbo::BezPath>, RenderError> {
    let Some(glyph) = outlines.get(skrifa::GlyphId::new(id)) else {
        return Ok(None);
    };
    let mut path = kurbo::BezPath::new();
    let mut pen = PathPen { path: &mut path };
    glyph
        .draw(
            DrawSettings::unhinted(
                skrifa::instance::Size::unscaled(),
                skrifa::instance::LocationRef::new(coords),
            ),
            &mut pen,
        )
        .map_err(|e| RenderError::Font(format!("glyph {id}: {e}")))?;
    Ok(Some(path))
}

/// A per-glyph transform must be finite and invertible.
pub fn checked_transform(glyph: &cherenkov::Glyph) -> Result<Affine, RenderError> {
    let t = glyph.transform.unwrap_or(Affine::IDENTITY);
    if !t.is_finite() || !t.inverse().is_finite() {
        return Err(RenderError::Render(
            "glyph transform must be finite and invertible".into(),
        ));
    }
    Ok(t)
}

/// How a glyph is placed: pure translations fold into the position and
/// keep the mask-cache path; anything else is realized as outline
/// coverage.
pub enum GlyphPlacement {
    /// The glyph with a pure translation folded into `x`/`y`.
    Translate(cherenkov::Glyph),
    /// `translate(x, y) * transform`, applied before the font scale.
    Outline(Affine),
}

/// Validates `glyph.transform` and classifies its placement.
#[expect(clippy::float_cmp, reason = "exact identity coefficients")]
#[expect(
    clippy::many_single_char_names,
    reason = "a/b/c/d/e/f are the conventional affine coefficient names"
)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "glyph positions are f32 by design"
)]
pub fn classify(glyph: &cherenkov::Glyph) -> Result<GlyphPlacement, RenderError> {
    if glyph.transform.is_none() {
        return Ok(GlyphPlacement::Translate(*glyph));
    }
    let t = checked_transform(glyph)?;
    let [a, b, c, d, e, f] = t.as_coeffs();
    if a == 1.0 && b == 0.0 && c == 0.0 && d == 1.0 {
        let mut glyph = *glyph;
        glyph.x += e as f32;
        glyph.y += f as f32;
        glyph.transform = None;
        return Ok(GlyphPlacement::Translate(glyph));
    }
    Ok(GlyphPlacement::Outline(
        Affine::translate((f64::from(glyph.x), f64::from(glyph.y))) * t,
    ))
}

/// Unhinted outlines in run coordinates for semantic glyph strokes.
/// Strokes use the font's outline, including on COLR fonts; palette paint
/// graphs apply only to filled glyphs. Missing outlines are explicit errors.
pub fn stroke_outlines(
    font: &FontData,
    run: &cherenkov::GlyphRun,
) -> Result<Vec<kurbo::BezPath>, RenderError> {
    let font_ref = skrifa::FontRef::from_index(&font.data, font.index)
        .map_err(|e| RenderError::Font(e.to_string()))?;
    let upem = font_ref
        .head()
        .map_err(|e| RenderError::Font(e.to_string()))?
        .units_per_em();
    if upem == 0 {
        return Err(RenderError::Font("zero units_per_em".into()));
    }
    let scale = f64::from(run.size) / f64::from(upem);
    let coords: Vec<F2Dot14> = run.coords.iter().map(|c| F2Dot14::from_bits(*c)).collect();
    let outlines = font_ref.outline_glyphs();
    let mut paths = Vec::with_capacity(run.glyphs.len());
    for glyph in run.glyphs.iter() {
        let path = outline(&outlines, &coords, glyph.id)?.ok_or_else(|| {
            RenderError::Font(format!("glyph {} has no stroke outline", glyph.id))
        })?;
        let placement = Affine::translate((f64::from(glyph.x), f64::from(glyph.y)))
            * checked_transform(glyph)?
            * Affine::scale_non_uniform(scale, -scale);
        paths.push(placement * path);
    }
    Ok(paths)
}

/// The run-local box a shader paint over `run` covers under `transform`
/// (run-local to device): every glyph's outline box snapped out to whole
/// device pixels — the rectangles of the masks the GPU backend draws the
/// run with — then mapped back. `None` when no glyph has ink.
///
/// # Errors
/// [`RenderError::Font`] when the font does not parse.
#[cfg(feature = "shaders")]
pub fn ink_bounds(
    font: &FontData,
    run: &GlyphRun,
    transform: Affine,
) -> Result<Option<cherenkov::kurbo::Rect>, RenderError> {
    use cherenkov::kurbo::Shape as _;
    let font_ref = skrifa::FontRef::from_index(&font.data, font.index)
        .map_err(|e| RenderError::Font(e.to_string()))?;
    let upem = font_ref
        .head()
        .map_err(|e| RenderError::Font(e.to_string()))?
        .units_per_em();
    if upem == 0 {
        return Err(RenderError::Font("zero units_per_em".into()));
    }
    let scale = f64::from(run.size) / f64::from(upem);
    let coords: Vec<F2Dot14> = run.coords.iter().map(|c| F2Dot14::from_bits(*c)).collect();
    let outlines = font_ref.outline_glyphs();
    let mut device: Option<cherenkov::kurbo::Rect> = None;
    for glyph in run.glyphs.iter() {
        let Some(path) = outline(&outlines, &coords, glyph.id)? else {
            continue;
        };
        let placement = transform
            * Affine::translate((f64::from(glyph.x), f64::from(glyph.y)))
            * Affine::scale_non_uniform(scale, -scale);
        let ink = (placement * path).bounding_box();
        if ink.is_zero_area() {
            continue;
        }
        let ink = ink.expand();
        device = Some(device.map_or(ink, |device| device.union(ink)));
    }
    Ok(device.map(|device| transform.inverse().transform_rect_bbox(device)))
}

/// Quantizes one device-space coordinate onto the 1/4-pixel subpixel grid,
/// returning `(integer_coord, quarter_index_0_to_3, quarter_f32)`.
#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "quantized subpixel fractions are exact quarter-pixel values in [0, 0.75] and bounded coordinates fit i64"
)]
pub fn quantize_axis_idx(v: f64) -> (f64, u8, f32) {
    const BINS: f64 = 4.0;
    const INV_BINS: f64 = 0.25;
    const SUB: [f32; 4] = [0.0, 0.25, 0.5, 0.75];
    let q = v.mul_add(BINS, 0.5).floor();
    if q.abs() < 1e14 {
        let qi = q as i64;
        let idx = (qi & 3) as u8;
        return ((qi >> 2) as f64, idx, SUB[usize::from(idx)]);
    }
    let i = (q * INV_BINS).floor();
    let f = (i.mul_add(-BINS, q) * INV_BINS) as f32;
    let idx = ((f * 4.0) as u8) & 3;
    (i, idx, f)
}

/// Canonicalizes a glyph run's `(size, transform)` into a cache key's
/// `(size_bits, matrix)` pair. Pure positive uniform scale folds into
/// `size_bits` at 1/64th-pixel strike granularity with an identity 2×2.
#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "effective font size in 1/64 px fits u32"
)]
pub fn canonical_glyph_scale(size: f32, transform: Affine) -> (u32, [u32; 4], Option<f64>) {
    let [a, b, c, d, ..] = transform.as_coeffs();
    if a.to_bits() == d.to_bits() && b == 0.0 && c == 0.0 && a > 0.0 && a.is_finite() {
        let scaled = (f64::from(size) * a * 64.0).round();
        if scaled >= 0.0 && scaled <= f64::from(u32::MAX) {
            let size_bits = scaled as u32;
            return (
                size_bits,
                [1.0f32.to_bits(), 0, 0, 1.0f32.to_bits()],
                Some(f64::from(size_bits) / 64.0),
            );
        }
    }
    (
        (size * 64.0).round() as u32,
        [
            (a as f32).to_bits(),
            (b as f32).to_bits(),
            (c as f32).to_bits(),
            (d as f32).to_bits(),
        ],
        None,
    )
}

impl GlyphKey {
    /// Extracts the per-run strike portion of this key.
    #[inline]
    pub const fn strike(&self) -> StrikeKey {
        StrikeKey {
            font: self.font,
            size_bits: self.size_bits,
            matrix: self.matrix,
            coords_hash: self.coords_hash,
        }
    }

    /// Packs a quantized subpixel pair into the `u64` lookup key representation.
    #[inline]
    pub const fn pack_subpixel(subpixel: (f32, f32)) -> u64 {
        (subpixel.0.to_bits() as u64) | ((subpixel.1.to_bits() as u64) << 32)
    }

    /// Change just the glyph and quantized subpixel position; run identity stays exact.
    #[inline]
    pub const fn at(mut self, glyph: u32, subpixel: (f32, f32)) -> Self {
        self.glyph = glyph;
        self.subpixel = Self::pack_subpixel(subpixel);
        self
    }
}

/// The cache key for a glyph at a quantized device position — matching
/// the GPU slice's canonical scale and subpixel key.
pub fn glyph_key(run: &GlyphRun, glyph: u32, subpixel: (f32, f32), transform: Affine) -> GlyphKey {
    let coords_hash = if run.coords.is_empty() {
        0
    } else {
        let mut hasher = FxHasher::default();
        run.coords.hash(&mut hasher);
        hasher.finish()
    };
    let (size_bits, matrix, _) = canonical_glyph_scale(run.size, transform);
    GlyphKey {
        font: run.font.raw(),
        glyph,
        size_bits,
        subpixel: u64::from(subpixel.0.to_bits()) | (u64::from(subpixel.1.to_bits()) << 32),
        matrix,
        coords_hash,
    }
}

/// An [`OutlinePen`] collecting a glyph outline into a reusable `kurbo::BezPath`.
struct PathPen<'a> {
    path: &'a mut kurbo::BezPath,
}

impl OutlinePen for PathPen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to((f64::from(x), f64::from(y)));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to((f64::from(x), f64::from(y)));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.path.quad_to(
            (f64::from(cx0), f64::from(cy0)),
            (f64::from(x), f64::from(y)),
        );
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.path.curve_to(
            (f64::from(cx0), f64::from(cy0)),
            (f64::from(cx1), f64::from(cy1)),
            (f64::from(x), f64::from(y)),
        );
    }

    fn close(&mut self) {
        self.path.close_path();
    }
}

/// Reusable per-worker scratch for parallel glyph mask rasterization.
/// One instance lives per Rayon worker across an entire `resolve_glyphs`
/// batch, avoiding per-glyph heap allocations and nested Rayon dispatch.
#[derive(Default)]
pub struct GlyphScratch {
    location: Vec<F2Dot14>,
    path: kurbo::BezPath,
    edges: Vec<Edge>,
    raw: Vec<IntegerEdge>,
    boundaries: Vec<Boundary>,
    sweep: Sweep,
    compiler: Compiler,
}

/// Quantizes coverage in `[0.0, 1.0]` to an 8-bit mask texel without a libm
/// `roundf` call.
#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::suboptimal_flops,
    reason = "clamped non-negative value lies in 0.5..=255.5; avoids software FMA and roundf libcalls"
)]
fn quantize_u8(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Fills a glyph mask coverage span without emitting `memset` PLT calls for
/// narrow spans (`< 32` pixels), which make up almost all glyph runs.
#[expect(
    clippy::inline_always,
    reason = "narrow fixed-width overlapping stores avoid libc memset overhead per glyph row"
)]
#[inline(always)]
fn fill_u8_span(dst: &mut [u8], val: u8) {
    let len = dst.len();
    if len >= 32 {
        dst.fill(val);
        return;
    }
    if len >= 16 {
        let v = [val; 16];
        dst[..16].copy_from_slice(&v);
        dst[len - 16..].copy_from_slice(&v);
    } else if len >= 8 {
        let v = [val; 8];
        dst[..8].copy_from_slice(&v);
        dst[len - 8..].copy_from_slice(&v);
    } else if len >= 4 {
        let v = [val; 4];
        dst[..4].copy_from_slice(&v);
        dst[len - 4..].copy_from_slice(&v);
    } else if len >= 2 {
        let v = [val; 2];
        dst[..2].copy_from_slice(&v);
        dst[len - 2..].copy_from_slice(&v);
    } else if len == 1 {
        dst[0] = val;
    }
}

/// An empty mask (missing glyph, empty outline).
fn empty() -> GlyphMask {
    GlyphMask {
        left: 0,
        top: 0,
        w: 0,
        h: 0,
        cov: Box::new([]),
    }
}

/// Compiles mask-space edges in `scratch` into visible boundaries and
/// rasterizes them band-by-band into a compact 8-bit `w * h` mask.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::suboptimal_flops,
    reason = "shifted mask coordinates are >= 1.0 and small; avoids software FMA and roundf libcalls"
)]
fn rasterize_edges_u8(
    scratch: &mut GlyphScratch,
    left: i32,
    top: i32,
    w: usize,
    h: usize,
) -> Box<[u8]> {
    let (ox, oy) = (left as f32, top as f32);
    scratch.raw.clear();
    for e in &mut scratch.edges {
        e.x0 -= ox;
        e.x1 -= ox;
        e.y0 -= oy;
        e.y1 -= oy;
        let at = |v: f32| (f64::from(v) * 65536.0 + 0.5) as i64;
        scratch
            .raw
            .push(IntegerEdge::new(at(e.x0), at(e.y0), at(e.x1), at(e.y1)));
    }
    scratch.boundaries.clear();
    if cherenkov::lowering::proves_disjoint(&scratch.edges) {
        scratch.boundaries.extend(
            scratch
                .raw
                .iter()
                .copied()
                .filter(|e| e.top < e.bottom)
                .map(Boundary::new),
        );
    } else {
        scratch
            .sweep
            .compile(&scratch.raw, cherenkov::FillRule::NonZero);
        scratch
            .boundaries
            .extend(scratch.sweep.output.iter().map(|visible| {
                let mut e = scratch.raw[visible.source];
                if (e.y0 < e.y1) != (visible.sign > 0) {
                    std::mem::swap(&mut e.x0, &mut e.x1);
                    std::mem::swap(&mut e.y0, &mut e.y1);
                }
                e.top = visible.top;
                e.bottom = visible.bottom;
                Boundary::new(e)
            }));
    }
    let mut mask = vec![0u8; w * h];
    for y0 in (0..h).step_by(BAND_H) {
        let rows = (h - y0).min(BAND_H);
        scratch
            .compiler
            .prepare_boundaries(&scratch.boundaries, y0..y0 + rows, w);
        scratch.compiler.rows(rows, |y, range, run| {
            let row = &mut mask[(y0 + y) * w..(y0 + y + 1) * w];
            match run {
                Run::Uniform(uniform) => {
                    let alpha = quantize_u8(uniform.0);
                    if alpha != 0 {
                        fill_u8_span(&mut row[range], alpha);
                    }
                }
                _ => {
                    for (i, x) in range.enumerate() {
                        row[x] = quantize_u8(run.at(i));
                    }
                }
            }
        });
    }
    mask.into_boxed_slice()
}

/// Rasterizes one glyph's compact 8-bit coverage mask using reusable worker
/// scratch, without nested parallelism or a throwaway `EdgeTiles` tree.
///
/// The outline is drawn at `Size::unscaled` in font units, y flipped, scaled
/// by `size / upem`, transformed by the run's 2x2, offset by the subpixel
/// position, flattened to 0.05 device px, and integrated over the glyph's own
/// bbox.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    reason = "glyph mask coordinates are small; a/b/c/d/m are affine names"
)]
pub fn rasterize_mask_with_scratch(
    font_ref: &skrifa::FontRef<'_>,
    upem: u16,
    req: &GlyphReq,
    scratch: &mut GlyphScratch,
) -> GlyphMask {
    let outlines = font_ref.outline_glyphs();
    let Some(outline) = outlines.get(skrifa::GlyphId::new(req.glyph_id)) else {
        return empty();
    };
    scratch.location.clear();
    if !req.coords.is_empty() {
        scratch
            .location
            .extend(req.coords.iter().map(|c| F2Dot14::from_bits(*c)));
    }
    scratch.path.truncate(0);
    let mut pen = PathPen {
        path: &mut scratch.path,
    };
    let settings = DrawSettings::unhinted(
        skrifa::instance::Size::unscaled(),
        skrifa::instance::LocationRef::new(&scratch.location),
    );
    if outline.draw(settings, &mut pen).is_err() || scratch.path.is_empty() {
        return empty();
    }
    // Font units to device pixels: y flips, scale is size per em, then
    // the run's transform's linear part — matching `canonical_glyph_scale`.
    let upem_f64 = f64::from(upem);
    let (scale, m) = req.effective_size.map_or_else(
        || {
            let s = f64::from(req.size) / upem_f64;
            let [a, b, c, d] = req.matrix;
            let m = Affine::new([
                f64::from(a),
                f64::from(b),
                f64::from(c),
                f64::from(d),
                0.0,
                0.0,
            ]) * Affine::scale_non_uniform(s, -s);
            (s, m)
        },
        |effective_size| {
            let s = effective_size / upem_f64;
            (s, Affine::scale_non_uniform(s, -s))
        },
    );
    let (fx, fy) = req.subpixel;
    let offset = Vec2::new(f64::from(fx), f64::from(fy));
    scratch.edges.clear();
    let mut bbox = kurbo::Rect::new(f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut last = Point::ORIGIN;
    let mut start = Point::ORIGIN;
    let mut line = |p0: Point, p1: Point| {
        if p0 == p1 {
            return;
        }
        let a = m * p0 + offset;
        let b = m * p1 + offset;
        bbox = bbox.union_pt(a).union_pt(b);
        scratch.edges.push(Edge {
            x0: a.x as f32,
            y0: a.y as f32,
            x1: b.x as f32,
            y1: b.y as f32,
        });
    };
    // Every subpath is closed: an open contour is closed implicitly.
    kurbo::flatten(&scratch.path, 0.05 / scale.max(1e-6), |el| match el {
        PathEl::MoveTo(p) => {
            line(last, start);
            start = p;
            last = p;
        }
        PathEl::LineTo(p) => {
            line(last, p);
            last = p;
        }
        PathEl::QuadTo(..) | PathEl::CurveTo(..) => unreachable!("flatten emits lines"),
        PathEl::ClosePath => {
            line(last, start);
            last = start;
        }
    });
    line(last, start);
    if scratch.edges.is_empty() || bbox.width() <= 0.0 || bbox.height() <= 0.0 {
        return empty();
    }
    let left = bbox.x0.floor() as i32 - 1;
    let top = bbox.y0.floor() as i32 - 1;
    let right = bbox.x1.ceil() as i32 + 1;
    let bottom = bbox.y1.ceil() as i32 + 1;
    let (w, h) = ((right - left) as usize, (bottom - top) as usize);
    let cov = rasterize_edges_u8(scratch, left, top, w, h);
    GlyphMask {
        left,
        top,
        w: w as u32,
        h: h as u32,
        cov,
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn duplicate_and_oversized_masks_do_not_inflate_cache_bytes() {
        let run = GlyphRun {
            font: cherenkov::FontId::new(1),
            size: 12.0,
            coords: Vec::new().into(),
            glyphs: Vec::new().into(),
            style: cherenkov::GlyphStyle::Fill,
        };
        let key = glyph_key(&run, 1, (0.0, 0.0), Affine::IDENTITY);
        let mask = Arc::new(GlyphMask {
            left: 0,
            top: 0,
            w: 2,
            h: 2,
            cov: vec![255u8; 4].into_boxed_slice(),
        });
        let mut cache = GlyphCache::new(4);
        cache.insert_batch(vec![(key, mask.clone()), (key, mask.clone())]);
        assert_eq!(cache.bytes(), 4);
        cache.set_budget(2);
        assert_eq!(cache.bytes(), 0);
        cache.insert_batch(vec![(key, mask)]);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn quantize_u8_matches_rounded_unit_interval() {
        assert_eq!(quantize_u8(-0.1), 0);
        assert_eq!(quantize_u8(0.0), 0);
        assert_eq!(quantize_u8(1.0), 255);
        assert_eq!(quantize_u8(1.5), 255);
        for v in 0..=255u8 {
            let f = f32::from(v) / 255.0;
            assert_eq!(quantize_u8(f), v);
        }
    }

    #[test]
    fn fill_u8_span_covers_all_short_and_long_lengths() {
        for len in 0..=64 {
            let mut buf = vec![0xAAu8; len + 2];
            fill_u8_span(&mut buf[1..=len], 0x55);
            assert_eq!(buf[0], 0xAA);
            assert_eq!(buf[len + 1], 0xAA);
            assert!(buf[1..=len].iter().all(|&b| b == 0x55));
        }
    }
}
