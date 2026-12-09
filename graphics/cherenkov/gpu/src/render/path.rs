//! CPU coverage rasterization of general paths: sparse strips into atlas
//! cells, plus the cache key for replaying them.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use cherenkov::{FillRule, ShapeData};
use kurbo::{Affine, BezPath, PathEl, Point, Rect, Shape as _, Vec2};
use rustc_hash::FxHasher;

use crate::render::glyph::{CellTexels, PathCell, PathEmit};
use crate::render::instance::Instance;
#[cfg(test)]
use crate::render::raster::Raster;
use crate::render::raster::{self, Band, BandRaster};
use cherenkov::RenderError;

pub mod stroke;
use stroke::{DashTable, GpuStrokeRecord, StrokeParams};

/// Coverage strip height in device rows.
pub const STRIP_H: usize = 4;

/// Coverage tile width in device columns.
pub const TILE_W: usize = 16;

/// A path whose raster bbox fits inside this edge length is emitted as one
/// whole-bbox cell, skipping strips.
const SMALL_BBOX: f64 = 32.0;

/// Flattening tolerance in device pixels.
pub const FLATTEN: f64 = 0.02;

/// Relative margin on a straight chord's slope in a row profile: it
/// covers the kernels' f32 chord against the f64 one it was bound from.
const SLOPE_MARGIN: f64 = 1.0 / 4096.0;

/// A semantic shape as a local `BezPath`: its outline (shared with every
/// other lowering through [`cherenkov::lowering::shape_outline`]), or the
/// open segment of a line.
#[must_use]
pub fn shape_path(shape: &ShapeData, tolerance: f64) -> BezPath {
    match shape {
        ShapeData::Line(l) => l.to_path(tolerance),
        _ => {
            cherenkov::lowering::shape_outline(shape, tolerance)
                .expect("every shape but a line has an outline")
                .0
        }
    }
}

/// Flattens `path` (already in device space) at `tolerance` px into
/// `(x0, y0, x1, y1)` segments and their device bbox. Every subpath is
/// closed: fills close open contours implicitly.
#[expect(clippy::cast_possible_truncation, reason = "device coords are f32")]
pub fn flatten_segments(path: &BezPath, tolerance: f64) -> (Vec<(f32, f32, f32, f32)>, Rect) {
    let mut segments = Vec::new();
    let mut bbox = Rect::new(f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut last = Point::ORIGIN;
    let mut start = Point::ORIGIN;
    let mut line = |p0: Point, p1: Point| {
        if p0 == p1 {
            return;
        }
        bbox = bbox.union_pt(p0).union_pt(p1);
        segments.push((p0.x as f32, p0.y as f32, p1.x as f32, p1.y as f32));
    };
    kurbo::flatten(path.clone(), tolerance, |el| match el {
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
    (segments, bbox)
}

/// Coverage policy for a path's flattened segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageRoute {
    /// Choose deterministically from content and device-space work estimates.
    Automatic,
    /// Force the CPU scanline sweep in route comparisons.
    #[cfg(test)]
    Sweep,
    /// Use GPU flattening, coverage and classification.
    Gpu,
}

/// Minimum flattened workload that amortizes GPU coverage dispatch.
pub const GPU_ROUTE_MIN_ELEMENTS: usize = 4096;

/// Source element and curve counts used before device-space preparation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Complexity {
    elements: Option<(usize, usize)>,
}

impl Complexity {
    pub fn of(elements: &[PathEl]) -> Self {
        let curves = elements
            .iter()
            .filter(|el| matches!(el, PathEl::QuadTo(..) | PathEl::CurveTo(..)))
            .count();
        Self {
            elements: Some((elements.len(), curves)),
        }
    }

    pub fn of_shape(shape: &ShapeData) -> Self {
        match shape {
            ShapeData::Path { elements, .. } => Self::of(elements),
            _ => Self { elements: None },
        }
    }

    pub const fn fill_candidate(self) -> bool {
        match self.elements {
            // Each cubic/quad verb can flatten into many segments at device
            // scale; `automatic_gpu_leaf` checks exact `bound.segments` next.
            Some((elements, curves)) => {
                elements.saturating_add(curves.saturating_mul(15)) >= GPU_ROUTE_MIN_ELEMENTS
            }
            None => true,
        }
    }

    /// Whether the path has zero curve verbs and its element count fits the
    /// streaming analytic polyline bound (`2..=max_elements`).
    pub const fn straight_polyline_candidate(self, max_elements: usize) -> bool {
        matches!(self.elements, Some((elements, 0)) if elements >= 2 && elements <= max_elements)
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    pub const fn weight(self) -> usize {
        match self.elements {
            Some((elements, curves)) => elements.saturating_add(curves.saturating_mul(15)),
            None => 128,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "a conservative workload estimate, not a buffer size"
    )]
    pub fn stroke_candidate(self, stroke: &kurbo::Stroke, raster: Affine) -> bool {
        let Some((elements, curves)) = self.elements else {
            return true;
        };
        if !stroke.dash_pattern.is_empty() {
            return true;
        }
        // Each stroked polyline segment emits two offset sides plus join
        // segments at each vertex (up to two for miter, one for bevel).
        // For round arcs, acos(1-x) >= sqrt(2*x) bounds the chord count
        // without expanding the outline. The compute stroker uses tolerance/2.
        let expansion = if matches!(stroke.join, kurbo::Join::Round)
            || matches!(stroke.start_cap, kurbo::Cap::Round)
            || matches!(stroke.end_cap, kurbo::Cap::Round)
        {
            let tolerance = FLATTEN / raster.spectral_norm().max(1e-12);
            let half_width = stroke.width * 0.5;
            let arc = (std::f64::consts::FRAC_PI_2 * (half_width / tolerance).sqrt())
                .ceil()
                .max(1.0);
            4.0_f64.mul_add(arc, 2.0)
        } else if matches!(stroke.join, kurbo::Join::Miter) {
            4.0
        } else {
            3.0
        };
        let effective = elements.saturating_add(curves.saturating_mul(7));
        effective as f64 * expansion >= GPU_ROUTE_MIN_ELEMENTS as f64
    }
}

/// A coverage grid over an integer device-space rect.
pub struct Coverage {
    /// Device origin of the grid.
    pub x: f64,
    /// Device origin of the grid.
    pub y: f64,
    /// Columns.
    pub w: usize,
    /// Rows.
    pub h: usize,
    /// True when the rasterization bbox was clipped by the surface rect:
    /// the coverage is only valid at the offset it was rasterized under.
    pub clipped: bool,
    /// Row-major coverage in `[0, 1]`.
    pub data: Vec<f32>,
}

/// Rasterizes flattened device-space `segments` spanning `bbox` under
/// `rule`, over `bbox` inflated by 1 px and clipped to the surface rect.
/// `None` when the path misses the surface entirely. `scratch` lends its
/// band rasterizer.
pub fn rasterize(
    segments: &[(f32, f32, f32, f32)],
    bbox: Rect,
    surface: (f64, f64),
    rule: FillRule,
    scratch: &mut EmitScratch,
) -> Option<Coverage> {
    sweep(segments, bbox, surface, rule, &mut scratch.raster)
}

fn sweep(
    segments: &[(f32, f32, f32, f32)],
    bbox: Rect,
    surface: (f64, f64),
    rule: FillRule,
    scratch: &mut BandRaster,
) -> Option<Coverage> {
    let (x0, y0, w, h, clipped) = grid(bbox, surface)?;
    let (segments, rule) = resolve(segments, rule);
    let mut data = Vec::with_capacity(w * h);
    queue(scratch, &segments, Vec2::new(-x0, -y0), (w, h), rule);
    scratch.finish_choose(&mut |band, _| match band {
        Band::Dense(coverage) => data.extend_from_slice(coverage),
        Band::Sparse(runs, ends) => {
            let mut start = 0;
            for &end in ends {
                let row_start = data.len();
                for &(column, coverage) in &runs[start..end] {
                    data.resize(row_start + column as usize, coverage);
                }
                start = end;
            }
        }
    });
    Some(Coverage {
        x: x0,
        y: y0,
        w,
        h,
        clipped,
        data,
    })
}

/// Reusable path-emission buffers: the band rasterizer and the per-band
/// class runs. The owner keeps one across paths and frames so emission
/// allocates only for growth.
#[derive(Debug, Default)]
pub struct EmitScratch {
    raster: BandRaster,
    /// A dense band's [`Columns`].
    columns: Vec<u8>,
    /// A sparse band's [`Run`]s.
    runs: Vec<Run>,
}

impl EmitScratch {
    /// Empty buffers; the first emissions size them.
    pub const fn new() -> Self {
        Self {
            raster: BandRaster::new(),
            columns: Vec::new(),
            runs: Vec::new(),
        }
    }

    /// Heap bytes the buffers hold between emissions.
    pub const fn heap_bytes(&self) -> u64 {
        self.raster.heap_bytes()
            + (self.columns.capacity() + self.runs.capacity() * size_of::<Run>()) as u64
    }
}

/// Rasterizes and emits in one pass: each sealed `STRIP_H`-row coverage
/// band is classified and emitted directly, so the `w × h` coverage grid
/// never materializes. Cell texels append to `arena`; the bool is
/// `Coverage::clipped`.
///
/// The direct device-space route retained geometry superseded: kept
/// for the `emit_eq` reference tests as the same winding-processing
/// pipeline — grid, `resolve`, then the shared [`emit_resolved`]
/// kernel.
#[cfg(test)]
#[expect(clippy::type_complexity)]
pub fn rasterize_emit(
    segments: &[(f32, f32, f32, f32)],
    bbox: Rect,
    surface: (f64, f64),
    rule: FillRule,
    scratch: &mut EmitScratch,
    arena: &mut Vec<u8>,
) -> Option<Result<(PathEmit, Vec<CellTexels>, bool), RenderError>> {
    let grid @ (x0, y0, ..) = grid(bbox, surface)?;
    let (segments, rule) = resolve(segments, rule);
    Some(emit_resolved(
        &segments,
        Vec2::new(-x0, -y0),
        grid,
        rule,
        scratch,
        arena,
    ))
}

/// The emission kernel shared by `rasterize_emit` and the retained
/// geometry route: `segments` are already winding-resolved and stored
/// in a frame that `offset` maps into raster space — each queued
/// endpoint is read at `segment + offset`, so a placement needs no
/// translated copy. `grid` is [`grid`]'s result over the placed
/// device-space bbox: the emitted rects land in device space exactly
/// like the direct route's. The bool is `Coverage::clipped`.
#[expect(clippy::cast_precision_loss)]
pub fn emit_resolved(
    segments: &[(f32, f32, f32, f32)],
    offset: Vec2,
    grid: (f64, f64, usize, usize, bool),
    rule: FillRule,
    scratch: &mut EmitScratch,
    arena: &mut Vec<u8>,
) -> Result<(PathEmit, Vec<CellTexels>, bool), RenderError> {
    let (x0, y0, w, h, clipped) = grid;
    let EmitScratch {
        raster,
        columns,
        runs,
    } = scratch;
    if (w as f64) <= SMALL_BBOX && (h as f64) <= SMALL_BBOX {
        // One whole-bbox cell needs the texels: collect the (small)
        // coverage and emit it like `emit` does.
        let mut data = Vec::with_capacity(w * h);
        queue(raster, segments, offset, (w, h), rule);
        raster.finish(&mut |band: &[f32]| data.extend_from_slice(band));
        let coverage = Coverage {
            x: x0,
            y: y0,
            w,
            h,
            clipped,
            data,
        };
        return emit(&coverage, arena).map(|(p, r)| (p, r, clipped));
    }
    let mut out = PathEmit::default();
    let mut rasters = Vec::new();
    // The grid's area bounds every texel this emission can produce; it
    // is reserved at the first cell, so the arena grows at most once per
    // emitted path and an empty emission never touches it.
    let mut reserve = w * h;
    let mut err = None;
    let mut sink = |band: Band<'_>, sy: usize| {
        if err.is_some() {
            return;
        }
        let r = match band {
            Band::Dense(strip) => emit_strip(
                strip,
                w,
                x0,
                y0,
                sy,
                strip.len() / w,
                columns,
                &mut out,
                &mut rasters,
                arena,
                &mut reserve,
            ),
            Band::Sparse(coverage, ends) => emit_strip_sparse(
                coverage,
                ends,
                w,
                x0,
                y0,
                sy,
                runs,
                &mut out,
                &mut rasters,
                arena,
                &mut reserve,
            ),
        };
        if let Err(e) = r {
            err = Some(e);
        }
    };
    queue(raster, segments, offset, (w, h), rule);
    raster.finish_choose(&mut sink);
    err.map_or(Ok((out, rasters, clipped)), Err)
}

/// The integer raster grid for `bbox` inflated by 1 px and clipped to
/// the surface rect: origin, size, and whether clipping happened.
#[expect(clippy::cast_possible_truncation)]
#[expect(clippy::cast_sign_loss)]
pub fn grid(bbox: Rect, surface: (f64, f64)) -> Option<(f64, f64, usize, usize, bool)> {
    let (r, clipped) = clipped_grid(bbox, surface);
    let w = r.width() as usize;
    let h = r.height() as usize;
    (w > 0 && h > 0).then_some((r.x0, r.y0, w, h, clipped))
}

/// Intersect before rounding: a fractional zero-area intersection must not
/// grow into a one-pixel strip outside the surface.
fn clipped_grid(bbox: Rect, surface: (f64, f64)) -> (Rect, bool) {
    let inflated = bbox.inflate(1.0, 1.0);
    let r = inflated.intersect(Rect::new(0.0, 0.0, surface.0, surface.1));
    let clipped = r != inflated;
    (
        if r.is_zero_area() {
            Rect::ZERO
        } else {
            r.expand()
        },
        clipped,
    )
}

/// The segments `resolve_winding` settles on, borrowed when it leaves the
/// input unchanged.
type Segments<'a> = std::borrow::Cow<'a, [(f32, f32, f32, f32)]>;

/// `resolve_winding`'s output plus the rule it leaves: resolved input
/// rasterizes as `NonZero`.
fn resolve(segments: &[(f32, f32, f32, f32)], rule: FillRule) -> (Segments<'_>, FillRule) {
    let resolved = cherenkov::lowering::resolve_winding(segments, rule).into_resolved();
    let rule = if resolved.is_some() {
        FillRule::NonZero
    } else {
        rule
    };
    (
        resolved.map_or(
            std::borrow::Cow::Borrowed(segments),
            std::borrow::Cow::Owned,
        ),
        rule,
    )
}

/// Queues clipped segments while preserving their input order. `offset`
/// maps a stored coordinate into the raster grid's space: each endpoint
/// is read at `segment + offset` in f64, so a stored frame whose
/// coordinates sit near the origin keeps its f32 precision at any
/// device placement.
#[expect(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn queue(
    scratch: &mut BandRaster,
    segments: &[(f32, f32, f32, f32)],
    offset: Vec2,
    size: (usize, usize),
    rule: FillRule,
) {
    let (w, h) = size;
    scratch.reset(w, h, rule);
    scratch.reserve_edges(segments.len());
    for &(sx0, sy0, sx1, sy1) in segments {
        clip_x(
            &mut |a, b, c, d| scratch.draw(a, b, c, d),
            (f64::from(sx0) + offset.x) as f32,
            (f64::from(sy0) + offset.y) as f32,
            (f64::from(sx1) + offset.x) as f32,
            (f64::from(sy1) + offset.y) as f32,
            w as f32,
        );
    }
}

/// Clips a segment to `0 <= x <= w` in raster space and draws it into
/// `raster`, keeping the winding deposit the un-clipped edge would have
/// made on the covered columns. Deposits only propagate rightward, so an
/// edge's part at `x < 0` is not dropped: it is drawn as a vertical stub
/// at `x = 0` spanning the same rows, which deposits the full signed area
/// into column 0. Segments at `x > w` are dropped outright — their
/// deposits land in the unread trailing column or beyond. Row clipping is
/// `Raster`'s job: `y` is left untouched.
fn clip_x(draw: &mut impl FnMut(f32, f32, f32, f32), x0: f32, y0: f32, x1: f32, y1: f32, w: f32) {
    if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
        return;
    }
    let dx = x1 - x0;
    let dy = y1 - y0;
    if dx.abs() <= f32::EPSILON {
        if x0 <= w {
            let x = x0.max(0.0);
            draw(x, y0, x, y1);
        }
        return;
    }
    // The rows the segment runs at `x < 0` deposit at column 0: `dx > 0`
    // enters through the left edge at `tz`, `dx < 0` exits through it.
    let tz = -x0 / dx;
    if dx > 0.0 && x0 < 0.0 {
        draw(0.0, y0, 0.0, dy.mul_add(tz.min(1.0), y0));
    } else if dx < 0.0 && x1 < 0.0 {
        draw(0.0, dy.mul_add(tz.max(0.0), y0), 0.0, y1);
    }
    let (enter, exit) = if dx > 0.0 { (0.0, w) } else { (w, 0.0) };
    let t0 = ((enter - x0) / dx).max(0.0);
    let t1 = ((exit - x0) / dx).min(1.0);
    if t0 >= t1 {
        return;
    }
    draw(
        dx.mul_add(t0, x0).clamp(0.0, w),
        dy.mul_add(t0, y0),
        dx.mul_add(t1, x0).clamp(0.0, w),
        dy.mul_add(t1, y0),
    );
}

/// One curve element encoded for the coverage kernel: three `vec4`s in
/// the compute input buffer — `(kind, n, path index, segment slot)`, the
/// start point and first control point, and the (padded) second control
/// point and end point. `n` is the uniform subdivision count
/// [`wang_segments`] picked, mirrored exactly by the flatten kernel.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuElement {
    /// `(kind, n, path index, segment slot)` as exact integers.
    pub head: [u32; 4],
    /// Start point and first control point.
    pub lo: [f32; 4],
    /// Second control point (padded with the first for a quad, unused
    /// for a line) and the end point.
    pub hi: [f32; 4],
}

/// A compute path and the capacity bound derived from those same elements.
#[derive(Clone)]
pub struct GpuPath {
    /// Local curve records consumed by the flatten kernel. Empty for a
    /// stroke, which has `strokes` instead.
    pub elements: Arc<[GpuElement]>,
    /// Stroke records consumed by the compute stroker. Empty for a fill.
    pub strokes: Arc<[GpuStrokeRecord]>,
    /// The stroke's per-path parameters; zero for a fill.
    pub stroke: StrokeParams,
    /// A dashed stroke's pattern and capacities.
    pub dash: Option<Arc<DashTable>>,
    /// The device hull under the encoding raster.
    hull: Rect,
    /// The encoding raster's translation: [`GpuPath::placed`] moves the
    /// hull by a translation's difference from it, so a placement is
    /// always measured from the encoding, never from an earlier placement.
    origin: Vec2,
    /// Device-space capacity and work estimates for these records.
    pub bound: GpuBound,
    /// Where `bound`'s bins and fragments lie along the device rows of
    /// the encoding frame, for [`GpuPath::row_slice`].
    profile: Arc<RowProfile>,
    /// A stroke's subpaths as [`InputUnit`]s in the encoding frame, in
    /// record order; empty for a fill, whose units are its elements.
    subpaths: Arc<[InputUnit]>,
    /// Conservative `(active_tiles, instance_cap, dilated_active)` deduplicated
    /// via a `16x4` tile bitset for large placements whose ceiling scale ratio
    /// stays in `[0.9985, 1.0]`. `dilated_active` dilates each set bit across
    /// its 2x2 neighborhood so clipped placements remain sound under arbitrary
    /// tile-origin phase shifts.
    pub(crate) tight_active: Option<(usize, usize, usize)>,
}

/// What a path's compute inputs, or a subset of them, add to a batch:
/// the counts [`GpuBound::segments`] and the dash table's
/// `stage_total`, `dashes` and `fragments` hold for the whole path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputCounts {
    /// Curve elements the flatten kernel reads.
    pub elements: usize,
    /// Stroke records the compute stroker reads.
    pub records: usize,
    /// Segments the inputs flatten or stroke to.
    pub segments: usize,
    /// A dashed stroke's staging entries.
    pub stage: usize,
    /// A dashed stroke's dashes.
    pub dashes: usize,
}

impl InputCounts {
    pub const fn add(&mut self, other: &Self) {
        self.elements += other.elements;
        self.records += other.records;
        self.segments += other.segments;
        self.stage += other.stage;
        self.dashes += other.dashes;
    }

    /// These counts less `other`, a subset of them.
    #[must_use]
    pub const fn less(mut self, other: &Self) -> Self {
        self.elements -= other.elements;
        self.records -= other.records;
        self.segments -= other.segments;
        self.stage -= other.stage;
        self.dashes -= other.dashes;
        self
    }
}

impl std::iter::Sum for InputCounts {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |mut sum, counts| {
            sum.add(&counts);
            sum
        })
    }
}

impl InputCounts {
    /// A dashed stroke's bound on its dash fragments, `F` of
    /// [`DashTable::fragments`].
    pub const fn dash_fragments(&self) -> usize {
        self.dashes.saturating_add(self.records)
    }
}

/// The smallest part of a path's compute input a row slice takes whole
/// or leaves out (water-rs/waterui#4131): a fill element, which the
/// flatten kernel reads alone, or a stroke subpath, whose records'
/// vertex links, joins, closing join and dash scan stay within it. The
/// geometry it produces reaches only the device rows `[top, bottom]`,
/// so a row window it does not reach is generated exactly without it.
#[derive(Clone, Copy, Debug)]
pub struct InputUnit {
    /// The first device row its geometry reaches.
    pub top: f64,
    /// The last device row its geometry reaches.
    pub bottom: f64,
    /// Its elements or stroke records, `[first, end)`.
    pub inputs: [u32; 2],
    /// What it adds to its path's counts.
    pub counts: InputCounts,
}

/// One contribution to a path's bin and fragment bound, and the
/// encoding-frame device rows `[top, bottom]` its geometry reaches.
#[derive(Clone, Copy, Debug, Default)]
struct RowCharge {
    top: f64,
    bottom: f64,
    /// Bins and fragments charged whole to any window reaching the rows.
    bins: u64,
    fragments: u64,
    /// Straight chords among them, bounded per band instead when that is
    /// tighter ([`StraightChords`]).
    straight: Option<StraightChords>,
    /// A dashed stroke record's share of the path's dash starts
    /// ([`DashCost`]): `on * polygon / period`, margins included.
    dashes: Option<f64>,
}

/// The bound one dash start adds to a dashed stroke (design section 6.6):
/// its extra fragment and start cap where it starts, its end cap where it
/// ends, within one period of arc length later.
///
/// A window's dash starts are at most those of the runs of consecutive
/// records reaching it, each run at most `on * ceil(length / period)`:
/// the records' fractional shares plus `on` per run. A run begins at a
/// subpath's first record, which carries `on` starts more, or at a record
/// whose rows reach past the window's first or last band, as its
/// predecessor's do not. The end caps reaching a window belong to dashes
/// starting within `reach` rows of it, so they are counted over the
/// window widened by `reach`; each subpath's terminal dot is one start
/// more on its last record.
#[derive(Clone, Copy, Debug)]
struct DashCost {
    on: u64,
    /// The extra fragment and the start cap.
    start: [u64; 2],
    /// The end cap.
    end: [u64; 2],
    /// One period in device rows.
    reach: f64,
}

/// Cumulative sums of the charges up to a band.
#[derive(Clone, Copy, Debug, Default)]
struct RowSums {
    bins: u64,
    fragments: u64,
    /// Dashed records' fractional dash starts.
    dashes: f64,
    /// Dashed records.
    records: u64,
}

impl RowSums {
    fn add(&mut self, charge: &RowCharge, whole: [u64; 2]) {
        self.bins += whole[0];
        self.fragments += whole[1];
        if let Some(dashes) = charge.dashes {
            self.dashes += dashes;
            self.records += 1;
        }
    }

    fn accumulate(&mut self, previous: Self) {
        self.bins += previous.bins;
        self.fragments += previous.fragments;
        self.dashes += previous.dashes;
        self.records += previous.records;
    }
}

/// Straight chords spanning a charge's rows, whose own bound is
/// `bins`/`fragments`. A straight chord's incidences in a band of `B`
/// rows are those of its piece within them: at most `B` rows tall and
/// `slope * B` wide, so at most `3 + ceil(B / 4)` strip bins and
/// `4 + ceil((slope + 1) * B)` cells, with two rows of margin for the
/// kernels' f32 chords. Summed over a window's bands this bounds the
/// window's share of a long edge, which the whole charge would count in
/// every window it reaches.
#[derive(Clone, Copy, Debug)]
struct StraightChords {
    chords: u64,
    /// `|dx| / |dy|` of the chords in device space, margins included.
    slope: f64,
    bins: u64,
    fragments: u64,
}

/// Where a path's [`GpuBound::bins`] and [`GpuBound::fragments`] lie
/// along its device rows, so one placement's grid can be generated in
/// row windows, each sized from the rows it covers alone
/// (water-rs/waterui#4108). Every contribution to the bound is charged
/// to the bands of rows its geometry reaches, widened by one row on
/// each side for the kernels' f32 evaluation and the row-boundary
/// incidences; the bound of a window is the sum of the contributions
/// that touch any of its bands. The kernels compute winding along rows
/// only, so a window's bins and fragments are exactly the incidences of
/// the segments reaching its rows.
///
/// Bands are one row, doubled until there are no more bands than
/// contributions, so the profile costs at most three cumulative pairs per
/// contribution and far fewer on a tall sparse path.
#[derive(Debug, Default)]
struct RowProfile {
    /// Encoding-frame device row of band 0's top edge.
    top: f64,
    /// Rows per band.
    band: f64,
    /// `starts[i]`: the sums of the contributions whose first band is
    /// below `i`.
    starts: Box<[RowSums]>,
    /// `ends[i]`: the same of the contributions whose last band is below `i`.
    ends: Box<[RowSums]>,
    /// `spread[i]`: the per-band bounds of straight chords summed over
    /// the bands below `i`.
    spread: Box<[[u64; 2]]>,
    /// A dashed stroke's cost per dash start.
    dash: Option<DashCost>,
}

impl RowProfile {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "band indices and counts of a finite device extent"
    )]
    fn new<'a>(
        charges: impl Iterator<Item = &'a RowCharge> + Clone,
        dash: Option<DashCost>,
    ) -> Self {
        let Some(top) = charges
            .clone()
            .map(|charge| charge.top - 1.0)
            .reduce(f64::min)
        else {
            return Self::default();
        };
        let top = top.floor();
        let bottom = charges
            .clone()
            .map(|charge| charge.bottom + 1.0)
            .fold(top, f64::max);
        let rows = (bottom - top).ceil().max(1.0) as u64;
        let count = charges.clone().count() as u64;
        let mut band = 1u64;
        while rows.div_ceil(band) > count {
            band *= 2;
        }
        let bands = usize::try_from(rows.div_ceil(band)).expect("bands fit usize") + 1;
        let band = band as f64;
        let index = |y: f64| (((y - top) / band).floor() as usize).min(bands - 1);
        let mut starts = vec![RowSums::default(); bands + 1];
        let mut ends = vec![RowSums::default(); bands + 1];
        // Per-band amounts as differences: `+` at the first band, `-` past
        // the last; one prefix makes them per band, a second cumulative.
        let mut spread = vec![[0i64; 2]; bands + 1];
        let rows_per_band = band + 2.0;
        for charge in charges {
            let (first, last) = (index(charge.top - 1.0), index(charge.bottom + 1.0));
            let mut whole = [charge.bins, charge.fragments];
            if let Some(chords) = charge.straight {
                let per_band = [
                    chords.chords * (3 + (rows_per_band / 4.0).ceil() as u64),
                    chords.chords * (4 + ((chords.slope + 1.0) * rows_per_band).ceil() as u64),
                ];
                let spanned = (last - first + 1) as u64;
                if per_band[1].saturating_mul(spanned) < chords.fragments {
                    for (axis, amount) in per_band.into_iter().enumerate() {
                        let amount = i64::try_from(amount).expect("a band's bound fits i64");
                        spread[first][axis] += amount;
                        spread[last + 1][axis] -= amount;
                    }
                } else {
                    whole[0] += chords.bins;
                    whole[1] += chords.fragments;
                }
            }
            starts[first + 1].add(charge, whole);
            ends[last + 1].add(charge, whole);
        }
        for sums in [&mut starts, &mut ends] {
            for i in 1..sums.len() {
                let previous = sums[i - 1];
                sums[i].accumulate(previous);
            }
        }
        let mut per_band = [0i64; 2];
        let mut cumulative = vec![[0u64; 2]; bands + 1];
        for i in 0..bands {
            for axis in 0..2 {
                per_band[axis] += spread[i][axis];
                cumulative[i + 1][axis] = cumulative[i][axis]
                    + u64::try_from(per_band[axis]).expect("per-band bounds are nonnegative");
            }
        }
        Self {
            top,
            band,
            starts: starts.into(),
            ends: ends.into(),
            spread: cumulative.into(),
            dash,
        }
    }

    /// The `(bins, fragments)` bound of the encoding-frame rows
    /// `[top, bottom)`: every whole contribution whose first band lies
    /// below the window's end band and whose last band does not lie below
    /// its first, the straight chords' bounds of the window's bands, and
    /// the dash starts of the dashed records reaching it ([`DashCost`]).
    fn window(&self, top: f64, bottom: f64) -> [u64; 2] {
        let Some((first, end)) = self.bands(top, bottom) else {
            return [0; 2];
        };
        let (starts, ends) = (self.starts[end], self.ends[first]);
        let (spread_end, spread_first) = (self.spread[end], self.spread[first]);
        let dashes = self.dash.map_or([0; 2], |dash| {
            let (near, far) = (
                self.dash_starts(dash, top, bottom),
                self.dash_starts(dash, top - dash.reach, bottom + dash.reach),
            );
            [0, 1].map(|axis| near * dash.start[axis] + far * dash.end[axis])
        });
        [
            starts.bins - ends.bins + spread_end[0] - spread_first[0] + dashes[0],
            starts.fragments - ends.fragments + spread_end[1] - spread_first[1] + dashes[1],
        ]
    }

    /// The bands `[first, end)` covering the encoding-frame rows
    /// `[top, bottom)`, when any do.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "band indices clamped to the profile"
    )]
    fn bands(&self, top: f64, bottom: f64) -> Option<(usize, usize)> {
        let bands = self.starts.len().saturating_sub(1);
        let index = |y: f64| ((y - self.top) / self.band).clamp(0.0, bands as f64);
        let (first, end) = (index(top).floor() as usize, index(bottom).ceil() as usize);
        (first < end).then_some((first, end))
    }

    /// The dash starts of the runs of dashed records reaching the rows
    /// `[top, bottom)` ([`DashCost`]).
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a nonnegative count of dash starts"
    )]
    fn dash_starts(&self, dash: DashCost, top: f64, bottom: f64) -> u64 {
        let Some((first, end)) = self.bands(top, bottom) else {
            return 0;
        };
        // Dashed records whose rows reach band `k`.
        let reaching = |k: usize| self.starts[k + 1].records - self.ends[k].records;
        let shares = (self.starts[end].dashes - self.ends[first].dashes).max(0.0);
        shares.ceil() as u64 + dash.on * (reaching(first) + reaching(end - 1))
    }

    fn heap_bytes(&self) -> usize {
        (self.starts.len() + self.ends.len()) * std::mem::size_of::<RowSums>()
            + self.spread.len() * std::mem::size_of::<[u64; 2]>()
    }
}

/// Decision R2's per-path buffer bound, computed in `O(n)` over the
/// curve elements from their device-space bounding boxes.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuBound {
    /// Segments the flatten kernel will produce.
    pub segments: usize,
    /// Segment/strip incidences bounded by vertical control-polygon variation.
    pub bins: usize,
    /// Segment/cell incidences bounded by control-polygon L1 variation.
    pub fragments: usize,
    /// Upper bound on active 16x4 tiles touched by the path's segments.
    pub active_tiles: usize,
    /// Logical key stride; the kernel's tighter grid fits within it.
    pub grid_w: usize,
    /// Bound raster grid rows.
    pub grid_h: usize,
    /// Maximum combined span and cell instances the path can emit.
    pub instance_cap: usize,
    /// Maximum cell instances the path can emit.
    pub cell_cap: usize,
    /// Stored R8 bytes, excluding implicit full interiors.
    pub texels: usize,
    /// The bound grid is empty: the path cannot emit anything.
    pub empty: bool,
    /// The surface clips the conservative geometry hull.
    pub clipped: bool,
    /// Conservative device bounds, used by pass planning before compute.
    pub rect: [f32; 4],
}

impl GpuBound {
    /// Large, crossing-dense paths amortize compute dispatch and classification.
    /// A narrow visible clip does not reduce the CPU sweep over the full path.
    pub const fn prefers_gpu(&self) -> bool {
        let strips = self.grid_h.div_ceil(STRIP_H);
        !self.empty && self.segments >= GPU_ROUTE_MIN_ELEMENTS && self.bins >= strips * 32
    }

    /// The same bound seen from a frame moved by the integer vector `by`:
    /// the geometry and the surface clip move together, so only the
    /// grid's position changes — its size, clipping and capacities hold.
    /// A retained coverage entry's placement-relative frame is the device
    /// frame shifted by `−offset` (water-rs/waterui#3081).
    #[expect(
        clippy::cast_possible_truncation,
        reason = "device coordinates are f32; the shift is an integer"
    )]
    pub const fn shifted(mut self, by: Vec2) -> Self {
        let (x, y) = (by.x as f32, by.y as f32);
        self.rect = [
            self.rect[0] + x,
            self.rect[1] + y,
            self.rect[2] + x,
            self.rect[3] + y,
        ];
        self
    }
}

/// The uniform subdivision count for `kind` (1 quad, 2 cubic) whose
/// control hull sits at `points` in device space, at the `FLATTEN`
/// tolerance. The kernel subdivides uniformly into exactly this many
/// segments; the same closed form runs here so the segment slots match.
#[expect(
    clippy::cast_possible_truncation,
    reason = "subdivision counts are small"
)]
#[expect(clippy::cast_sign_loss)]
fn wang_segments(kind: u32, p0: Point, a: Point, b: Point, p1: Point) -> usize {
    let second = match kind {
        0 => return 1,
        1 => (p0.to_vec2() - a.to_vec2() * 2.0 + p1.to_vec2()).hypot() * 2.0,
        _ => {
            (p0.to_vec2() - a.to_vec2() * 2.0 + b.to_vec2())
                .hypot()
                .max((a.to_vec2() - b.to_vec2() * 2.0 + p1.to_vec2()).hypot())
                * 6.0
        }
    };
    // Linear interpolation error <= max|B''| / (8 n^2).
    (second / (8.0 * FLATTEN)).sqrt().ceil().max(1.0) as usize
}

/// Whether every point of an element is finite in f32, locally and under
/// `raster`. An element with a point that is not carries no geometry: the
/// sweep's `clip_x` and the oracle drop such segments, so encoders skip it
/// while the cursor still advances to its end. `kurbo::dash` emits a NaN
/// start for a dash that begins at an open subpath's end, which
/// `kurbo::stroke` widens into an all-NaN contour; one uploaded NaN poisons
/// the kernel's device bbox, and `classify` never returns
/// (water-rs/waterui#3156).
#[expect(clippy::cast_possible_truncation, reason = "device coords are f32")]
pub fn encodable(raster: Affine, points: &[Point]) -> bool {
    let finite = |p: Point| (p.x as f32).is_finite() && (p.y as f32).is_finite();
    points.iter().all(|&p| finite(p) && finite(raster * p))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "device extents and control-polygon variation are nonnegative"
)]
fn element_active_tiles(dev: Rect, variation: Vec2, degree: usize) -> usize {
    let dev_tile_cols = (dev.width() / 16.0).ceil() as usize + 2;
    let dev_tile_rows = (dev.height() / 4.0).ceil() as usize + 2;
    let bbox_tiles = dev_tile_cols.saturating_mul(dev_tile_rows);
    let var_tiles = 2
        * ((variation.x / 16.0).ceil() as usize + (variation.y / 4.0).ceil() as usize + 2 * degree);
    bbox_tiles.min(var_tiles)
}

/// The element walk state of [`gpu_bound`]: the encoded records so far,
/// the running bounds and the subpath cursor.
struct GpuEncode {
    out: Vec<GpuElement>,
    last: Point,
    start: Point,
    raster: Affine,
    bound: GpuBound,
    track_profile: bool,
    /// Each element's bound contribution and its device rows.
    charges: Vec<RowCharge>,
}

impl GpuEncode {
    /// Encodes one producing element — a line, quad or cubic from the
    /// cursor's `last` to `p1` — into a [`GpuElement`] and adds its
    /// device bbox to the hull and touched-cell bound.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "device coords are f32; absolute control-polygon variation is nonnegative"
    )]
    fn push(&mut self, hull: &mut Rect, kind: u32, a: Point, b: Point, p1: Point) {
        if kind == 0 && p1 == self.last {
            return;
        }
        let finite = |p: Point| (p.x as f32).is_finite() && (p.y as f32).is_finite();
        let p0 = self.last;
        let dp0 = self.raster * p0;
        let dp1 = self.raster * p1;
        let (da, db) = match kind {
            0 => (dp0, dp0),
            1 => (self.raster * a, dp0),
            _ => (self.raster * a, self.raster * b),
        };
        let ok = match kind {
            0 => finite(p0) && finite(p1) && finite(dp0) && finite(dp1),
            1 => finite(p0) && finite(a) && finite(p1) && finite(dp0) && finite(da) && finite(dp1),
            _ => {
                finite(p0)
                    && finite(a)
                    && finite(b)
                    && finite(p1)
                    && finite(dp0)
                    && finite(da)
                    && finite(db)
                    && finite(dp1)
            }
        };
        if !ok {
            self.last = p1;
            return;
        }
        // The subdivision count is measured on the device-space control
        // hull; the element itself is uploaded in local space for the
        // kernel to transform.
        let n = wang_segments(kind, dp0, da, db, dp1);
        let mut dev = Rect::from_points(dp0, dp1);
        if kind >= 1 {
            dev = dev.union_pt(da);
            if kind == 2 {
                dev = dev.union_pt(db);
            }
        }
        *hull = hull.union(dev);
        let variation = match kind {
            0 => Vec2::new((dp1.x - dp0.x).abs(), (dp1.y - dp0.y).abs()),
            1 => Vec2::new(
                (da.x - dp0.x).abs() + (dp1.x - da.x).abs(),
                (da.y - dp0.y).abs() + (dp1.y - da.y).abs(),
            ),
            _ => Vec2::new(
                (da.x - dp0.x).abs() + (db.x - da.x).abs() + (dp1.x - db.x).abs(),
                (da.y - dp0.y).abs() + (db.y - da.y).abs() + (dp1.y - db.y).abs(),
            ),
        };
        // Each chord visits at most |dx|+|dy|+3 cells, including
        // horizontal/vertical boundary ownership. Bezier variation is
        // bounded by its control polygon's variation.
        let bins = n * 2
            + (variation.y / f64::from(u32::try_from(STRIP_H).expect("strip height fits u32")))
                .ceil() as usize;
        let fragments = n * 3 + (variation.x + variation.y).ceil() as usize;
        // A degree-d Bezier curve has at most d x-monotone and d y-monotone
        // runs inside its control hull `dev`. Doubling the monotone boundary-
        // crossing count covers f32 rounding straddling an exact tile/strip edge.
        self.bound.bins += bins;
        self.bound.fragments += fragments;
        self.bound.active_tiles += element_active_tiles(dev, variation, (kind + 1) as usize);
        // The flattened chords lie in the control hull; a line is one
        // straight chord.
        if self.track_profile {
            let (bins, fragments) = (bins as u64, fragments as u64);
            self.charges.push(if kind == 0 && variation.y > 0.0 {
                RowCharge {
                    top: dev.y0,
                    bottom: dev.y1,
                    straight: Some(StraightChords {
                        chords: 1,
                        slope: variation.x / variation.y * (1.0 + SLOPE_MARGIN),
                        bins,
                        fragments,
                    }),
                    ..RowCharge::default()
                }
            } else {
                RowCharge {
                    top: dev.y0,
                    bottom: dev.y1,
                    bins,
                    fragments,
                    ..RowCharge::default()
                }
            });
        }
        self.out.push(GpuElement {
            head: [
                kind,
                u32::try_from(n).expect("subdivision count"),
                0,
                u32::try_from(self.bound.segments).expect("segment count"),
            ],
            lo: [p0.x as f32, p0.y as f32, a.x as f32, a.y as f32],
            hi: [b.x as f32, b.y as f32, p1.x as f32, p1.y as f32],
        });
        self.bound.segments += n;
        self.last = p1;
    }
}

/// Encodes `elements` (the local path elements, already closed through
/// `ClosePath`/`MoveTo` semantics) for the compute input buffer under
/// the device transform `raster`, and computes the R2 bound over their
/// device bounding boxes. Returns the element records (their `path` and
/// `slot` fields zeroed — the caller stamps them) and the bound.
pub fn prepare_gpu(elements: &[PathEl], raster: Affine, surface: (f64, f64)) -> GpuPath {
    prepare_gpu_inner(elements, raster, surface, true)
}

/// Like [`prepare_gpu`], without building the row-slicing profile (for
/// `CoverageRoute::Automatic`, where admitted paths always fit whole).
pub fn prepare_gpu_automatic(elements: &[PathEl], raster: Affine, surface: (f64, f64)) -> GpuPath {
    prepare_gpu_inner(elements, raster, surface, false)
}

fn prepare_gpu_inner(
    elements: &[PathEl],
    raster: Affine,
    surface: (f64, f64),
    track_profile: bool,
) -> GpuPath {
    let mut hull = Rect::new(f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut state = GpuEncode {
        out: Vec::with_capacity(elements.len()),
        last: Point::ORIGIN,
        start: Point::ORIGIN,
        raster,
        bound: GpuBound::default(),
        track_profile,
        charges: if track_profile {
            Vec::with_capacity(elements.len())
        } else {
            Vec::new()
        },
    };
    for &el in elements {
        match el {
            PathEl::MoveTo(p) => {
                state.push(&mut hull, 0, state.last, state.last, state.start);
                state.start = p;
                state.last = p;
            }
            PathEl::LineTo(p) => {
                let p0 = state.last;
                state.push(&mut hull, 0, p0, p0, p);
            }
            PathEl::QuadTo(c, p) => {
                state.push(&mut hull, 1, c, c, p);
            }
            PathEl::CurveTo(c0, c1, p) => {
                state.push(&mut hull, 2, c0, c1, p);
            }
            PathEl::ClosePath => {
                let p0 = state.last;
                let s = state.start;
                state.push(&mut hull, 0, p0, p0, s);
                state.last = s;
            }
        }
    }
    {
        let (p0, s) = (state.last, state.start);
        state.push(&mut hull, 0, p0, p0, s);
    }
    let (out, bound) = (state.out, state.bound);
    let [.., e, f] = raster.as_coeffs();
    let origin = Vec2::new(e, f);
    let profile = if track_profile {
        Arc::new(RowProfile::new(state.charges.iter(), None))
    } else {
        Arc::default()
    };
    let tight_active = dedup_fill_tiles(&out, raster, hull, bound.active_tiles);
    GpuPath {
        elements: out.into(),
        strokes: Arc::from([]),
        stroke: StrokeParams::default(),
        dash: None,
        bound,
        hull,
        origin,
        profile,
        subpaths: Arc::from([]),
        tight_active,
    }
    .placed(origin, surface)
}

/// Minimum grid tile count at which tile-bitset deduplication runs. Below
/// 16K tiles (~1 MiB worst-case arena), the additive bound is already tiny.
const TILE_BITSET_MIN_TILES: usize = 16_384;
/// Maximum grid tile count supported by the `32 KiB` deduplication bitset.
const TILE_BITSET_MAX_TILES: usize = 262_144;

/// Compact `16x4` tile bitset relative to a path's device hull origin,
/// deduplicating overlapping geometry for tighter unclipped arena bounds.
pub struct TileBitset {
    ox: f64,
    oy: f64,
    pad_x: f64,
    pad_y: f64,
    cols: usize,
    rows: usize,
    bits: Vec<u64>,
}

impl TileBitset {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "hull extents are finite and nonnegative"
    )]
    pub(crate) fn new(hull: Rect, additive_active: usize) -> Option<Self> {
        if hull.x0 > hull.x1 || hull.y0 > hull.y1 || !hull.is_finite() {
            return None;
        }
        let w = (hull.x1.ceil() - hull.x0.floor() + 2.0).max(0.0) as usize;
        let h = (hull.y1.ceil() - hull.y0.floor() + 2.0).max(0.0) as usize;
        let cols = w.div_ceil(TILE_W);
        let rows = h.div_ceil(STRIP_H);
        let total = cols.checked_mul(rows)?;
        if !(TILE_BITSET_MIN_TILES..=TILE_BITSET_MAX_TILES).contains(&total)
            || additive_active < total / 4
        {
            return None;
        }
        // Cover fractional origin shift [0, 1), f32 rounding (1.0), and up to
        // 0.15% uniform scale-down from the 1/512-octave ceiling.
        let pad_x = (0.0016 * hull.width()).mul_add(1.0, 2.5);
        let pad_y = (0.0016 * hull.height()).mul_add(1.0, 2.5);
        Some(Self {
            ox: hull.x0.floor() - 1.0,
            oy: hull.y0.floor() - 1.0,
            pad_x,
            pad_y,
            cols,
            rows,
            bits: vec![0u64; total.div_ceil(64)],
        })
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "tile indices are clamped to [0, cols/rows)"
    )]
    pub(crate) fn mark_rect(&mut self, x0: f64, y0: f64, x1: f64, y1: f64) {
        let c0 = ((x0 - self.ox - self.pad_x) / 16.0).floor().max(0.0) as usize;
        let c1 =
            (((x1 - self.ox + self.pad_x) / 16.0).floor().max(0.0) as usize).min(self.cols - 1);
        let r0 = ((y0 - self.oy - self.pad_y) / 4.0).floor().max(0.0) as usize;
        let r1 = (((y1 - self.oy + self.pad_y) / 4.0).floor().max(0.0) as usize).min(self.rows - 1);
        if c0 > c1 || r0 > r1 {
            return;
        }
        for r in r0..=r1 {
            let row_base = r * self.cols;
            let mut idx = row_base + c0;
            let end = row_base + c1;
            while idx <= end {
                let word = idx >> 6;
                let lo = idx & 63;
                let hi = (end - (word << 6)).min(63);
                let mask = (!0u64 >> (63 - (hi - lo))) << lo;
                self.bits[word] |= mask;
                idx = (word + 1) << 6;
            }
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "segment subdivision count is bounded to <= 64"
    )]
    pub(crate) fn mark_segment(&mut self, a: Point, b: Point, extra_pad: f64) {
        let dx = (b.x - a.x).abs();
        let dy = (b.y - a.y).abs();
        let steps = ((dx / 16.0).max(dy / 4.0).ceil() as usize).max(1);
        if steps > 64 {
            self.mark_rect(
                a.x.min(b.x) - extra_pad,
                a.y.min(b.y) - extra_pad,
                a.x.max(b.x) + extra_pad,
                a.y.max(b.y) + extra_pad,
            );
            return;
        }
        let inv = 1.0 / (steps as f64);
        let mut prev = a;
        for i in 1..=steps {
            let t = (i as f64) * inv;
            let next = Point::new((b.x - a.x).mul_add(t, a.x), (b.y - a.y).mul_add(t, a.y));
            self.mark_rect(
                prev.x.min(next.x) - extra_pad,
                prev.y.min(next.y) - extra_pad,
                prev.x.max(next.x) + extra_pad,
                prev.y.max(next.y) + extra_pad,
            );
            prev = next;
        }
    }

    fn mark_cubic(&mut self, p0: Point, c0: Point, c1: Point, p1: Point, depth: u8) {
        let x0 = p0.x.min(c0.x).min(c1.x).min(p1.x);
        let x1 = p0.x.max(c0.x).max(c1.x).max(p1.x);
        let y0 = p0.y.min(c0.y).min(c1.y).min(p1.y);
        let y1 = p0.y.max(c0.y).max(c1.y).max(p1.y);
        let approx_tiles = ((x1 - x0) / 16.0 + 1.0) * ((y1 - y0) / 4.0 + 1.0);
        if depth < 3 && approx_tiles > 24.0 {
            let m01 = p0.midpoint(c0);
            let m12 = c0.midpoint(c1);
            let m23 = c1.midpoint(p1);
            let q0 = m01.midpoint(m12);
            let q1 = m12.midpoint(m23);
            let mid = q0.midpoint(q1);
            self.mark_cubic(p0, m01, q0, mid, depth + 1);
            self.mark_cubic(mid, q1, m23, p1, depth + 1);
        } else {
            self.mark_rect(x0, y0, x1, y1);
        }
    }

    fn mark_quad(&mut self, p0: Point, c0: Point, p1: Point, depth: u8) {
        let x0 = p0.x.min(c0.x).min(p1.x);
        let x1 = p0.x.max(c0.x).max(p1.x);
        let y0 = p0.y.min(c0.y).min(p1.y);
        let y1 = p0.y.max(c0.y).max(p1.y);
        let approx_tiles = ((x1 - x0) / 16.0 + 1.0) * ((y1 - y0) / 4.0 + 1.0);
        if depth < 3 && approx_tiles > 24.0 {
            let m0 = p0.midpoint(c0);
            let m1 = c0.midpoint(p1);
            let mid = m0.midpoint(m1);
            self.mark_quad(p0, m0, mid, depth + 1);
            self.mark_quad(mid, m1, p1, depth + 1);
        } else {
            self.mark_rect(x0, y0, x1, y1);
        }
    }

    /// Returns `(active_tiles, tight_instance_cap, dilated_active)`.
    pub(crate) fn finish(self) -> (usize, usize, usize) {
        let mut active = 0usize;
        let mut inst_cap = 0usize;
        let mut dilated = 0usize;
        for r in 0..self.rows {
            let row_base = r * self.cols;
            let mut row_active = 0usize;
            let mut empty_runs = 0usize;
            let mut in_empty = false;
            let mut prev_m = false;
            for c in 0..self.cols {
                let idx = row_base + c;
                let set = (self.bits[idx >> 6] & (1u64 << (idx & 63))) != 0;
                if set {
                    row_active += 1;
                    in_empty = false;
                } else if !in_empty {
                    empty_runs += 1;
                    in_empty = true;
                }
                let above = r > 0 && {
                    let pidx = idx - self.cols;
                    (self.bits[pidx >> 6] & (1u64 << (pidx & 63))) != 0
                };
                let m = set | above;
                dilated += usize::from(m | prev_m);
                prev_m = m;
            }
            dilated += usize::from(prev_m);
            active += row_active;
            // Each active tile emits at most 2 instances; each maximal run of
            // empty tiles emits at most 2 solid spans (for a 4-row strip).
            inst_cap += (2 * self.cols).min(2 * row_active + 2 * empty_runs);
        }
        // Final extra row `r = self.rows` of the 2x2 dilation over `(0..=rows) x (0..=cols)`.
        if self.rows > 0 {
            let last_base = (self.rows - 1) * self.cols;
            let mut prev_m = false;
            for c in 0..self.cols {
                let idx = last_base + c;
                let m = (self.bits[idx >> 6] & (1u64 << (idx & 63))) != 0;
                dilated += usize::from(m | prev_m);
                prev_m = m;
            }
            dilated += usize::from(prev_m);
        }
        (active, inst_cap, dilated)
    }
}

fn dedup_fill_tiles(
    elements: &[GpuElement],
    raster: Affine,
    hull: Rect,
    additive_active: usize,
) -> Option<(usize, usize, usize)> {
    let mut set = TileBitset::new(hull, additive_active)?;
    for el in elements {
        let kind = el.head[0];
        let p0 = raster * Point::new(f64::from(el.lo[0]), f64::from(el.lo[1]));
        let p1 = raster * Point::new(f64::from(el.hi[2]), f64::from(el.hi[3]));
        match kind {
            0 => set.mark_segment(p0, p1, 0.0),
            1 => {
                let c0 = raster * Point::new(f64::from(el.lo[2]), f64::from(el.lo[3]));
                set.mark_quad(p0, c0, p1, 0);
            }
            _ => {
                let c0 = raster * Point::new(f64::from(el.lo[2]), f64::from(el.lo[3]));
                let c1 = raster * Point::new(f64::from(el.hi[0]), f64::from(el.hi[1]));
                set.mark_cubic(p0, c0, c1, p1, 0);
            }
        }
    }
    Some(set.finish())
}

impl GpuPath {
    /// The encoded geometry under the encoding raster's 2x2 and the
    /// translation `translation`, bound against the surface — without
    /// rebuilding its local curves.
    pub fn placed(&self, translation: Vec2, surface: (f64, f64)) -> Self {
        self.clone().with_bound(self.bound_at(translation, surface))
    }

    /// Like [`Self::placed`], when the geometry was prepared at a uniform
    /// ceiling scale `L_prep = (1 / scale) * L_actual` (`0 < scale <= 1.0`,
    /// `origin == Vec2::ZERO`): scales the stored device hull down by `scale`
    /// before placing at `translation`.
    pub fn placed_scaled(&self, scale: f64, translation: Vec2, surface: (f64, f64)) -> Self {
        if scale.to_bits() == 1.0_f64.to_bits() {
            return self.placed(translation, surface);
        }
        self.clone()
            .with_bound(self.bound_at_scaled(scale, translation, surface))
    }

    /// The same geometry under `bound`.
    pub const fn with_bound(mut self, bound: GpuBound) -> Self {
        self.bound = bound;
        self
    }

    /// Whether this path carries a row-slicing profile (`RowProfile`).
    pub fn has_slicing_profile(&self) -> bool {
        !self.profile.starts.is_empty()
    }

    /// [`GpuPath::placed`]'s bound alone: [`GpuPath::grid_bound`] of the
    /// grid the placement covers, positioned on it.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn bound_at(&self, translation: Vec2, surface: (f64, f64)) -> GpuBound {
        let (r, clipped) = clipped_grid(self.hull + (translation - self.origin), surface);
        let mut bound =
            self.grid_bound_tight(r.width() as usize, r.height() as usize, clipped, true);
        bound.rect = [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32];
        bound.clipped = clipped;
        bound
    }

    /// [`GpuPath::placed_scaled`]'s bound alone.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn bound_at_scaled(&self, scale: f64, translation: Vec2, surface: (f64, f64)) -> GpuBound {
        let h = self.hull - self.origin;
        let scaled = if h.x0 > h.x1 || h.y0 > h.y1 {
            h
        } else {
            Rect::new(h.x0 * scale, h.y0 * scale, h.x1 * scale, h.y1 * scale)
        };
        let (r, clipped) = clipped_grid(scaled + translation, surface);
        let mut bound = self.grid_bound_tight(
            r.width() as usize,
            r.height() as usize,
            clipped,
            scale >= 0.9985,
        );
        bound.rect = [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32];
        bound.clipped = clipped;
        bound
    }

    fn grid_bound_tight(&self, w: usize, h: usize, clipped: bool, scale_ok: bool) -> GpuBound {
        let mut base = self.bound;
        if scale_ok && let Some((active, inst_cap, dilated_active)) = self.tight_active {
            if !clipped {
                base.active_tiles = base.active_tiles.min(active);
                let mut bound = sized(base, w, h);
                bound.instance_cap = bound.instance_cap.min(inst_cap);
                bound.cell_cap = bound.cell_cap.min(bound.instance_cap);
                return bound;
            }
            // Left-edge clamping can activate at most one extra tile (col 0) per strip.
            let clipped_active = dilated_active.saturating_add(h.div_ceil(STRIP_H));
            base.active_tiles = base.active_tiles.min(clipped_active);
            return sized(base, w, h);
        }
        sized(base, w, h)
    }

    /// This path's bound on a `w` x `h` grid: everything
    /// [`GpuPath::bound_at`] derives except where the grid lies (`rect`)
    /// and whether the surface clips it (`clipped`), which keep this
    /// path's own. Every other field of a placed bound is a function of
    /// the grid size alone.
    pub fn grid_bound(&self, w: usize, h: usize) -> GpuBound {
        sized(self.bound, w, h)
    }

    /// The bound of the rows `[top, bottom)` alone of `bound`, this
    /// path's bound placed in a generation frame whose raster translates
    /// by `ty` vertically: the bins and fragments of the contributions
    /// reaching those rows ([`RowProfile`], never more than the whole
    /// path's), and the capacities of a grid that many rows tall. The
    /// kernels generate those rows from it once the record's clip is
    /// narrowed to them (water-rs/waterui#4108). `rows` lie within
    /// `bound.rect`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "device rows are f32 in the bound"
    )]
    pub fn row_slice(&self, bound: &GpuBound, ty: f64, rows: Range<i32>) -> GpuBound {
        // The generation frame is the encoding frame moved by the
        // difference of the two translations; the 2x2 is shared.
        let shift = ty - self.origin.y;
        let [bins, fragments] = self
            .profile
            .window(f64::from(rows.start) - shift, f64::from(rows.end) - shift);
        let mut slice = *bound;
        slice.bins = usize::try_from(bins).map_or(bound.bins, |bins| bins.min(bound.bins));
        slice.fragments = usize::try_from(fragments)
            .map_or(bound.fragments, |fragments| fragments.min(bound.fragments));
        slice.active_tiles = slice.fragments.min(bound.active_tiles);
        let height = usize::try_from(rows.end - rows.start).expect("a window of rows");
        let mut slice = sized(slice, bound.grid_w, height);
        slice.rect = [
            bound.rect[0],
            rows.start as f32,
            bound.rect[2],
            rows.end as f32,
        ];
        slice
    }

    /// The whole path's [`InputCounts`].
    pub fn inputs(&self) -> InputCounts {
        InputCounts {
            elements: self.elements.len(),
            records: self.strokes.len(),
            segments: self.bound.segments,
            stage: self.dash.as_deref().map_or(0, |dash| dash.stage_total),
            dashes: self.dash.as_deref().map_or(0, |dash| dash.dashes),
        }
    }

    /// The path's [`InputUnit`]s in input order, their rows in a
    /// generation frame whose raster is `raster`: each fill element's
    /// control hull, which holds its flattened chords, or each stroke
    /// subpath's rows, which the encoder charged its outline to
    /// ([`GpuPath::row_slice`] reads the same rows). The generation
    /// raster shares the encoding raster's 2x2.
    pub fn input_units(&self, raster: Affine) -> impl Iterator<Item = InputUnit> + '_ {
        let [_, yx, _, yy, _, ty] = raster.as_coeffs();
        let shift = ty - self.origin.y;
        let fills = self
            .elements
            .iter()
            .zip(0u32..)
            .map(move |(element, index)| {
                // A line's control points are its start and a quad's second
                // one is its first ([`GpuEncode::push`]), so all four points
                // span every element's hull.
                let [x0, y0, ax, ay] = element.lo.map(f64::from);
                let [bx, by, x1, y1] = element.hi.map(f64::from);
                let rows = [(x0, y0), (ax, ay), (bx, by), (x1, y1)]
                    .map(|(x, y)| yx.mul_add(x, yy.mul_add(y, ty)));
                InputUnit {
                    top: rows.into_iter().fold(f64::INFINITY, f64::min),
                    bottom: rows.into_iter().fold(f64::NEG_INFINITY, f64::max),
                    inputs: [index, index + 1],
                    counts: InputCounts {
                        elements: 1,
                        segments: element.head[1] as usize,
                        ..InputCounts::default()
                    },
                }
            });
        let strokes = self.subpaths.iter().map(move |&unit| InputUnit {
            top: unit.top + shift,
            bottom: unit.bottom + shift,
            ..unit
        });
        fills.chain(strokes)
    }

    /// Heap bytes these records and their row profile hold.
    pub fn heap_bytes(&self) -> usize {
        self.elements.len() * std::mem::size_of::<GpuElement>()
            + self.strokes.len() * std::mem::size_of::<GpuStrokeRecord>()
            + self.subpaths.len() * std::mem::size_of::<InputUnit>()
            + self.profile.heap_bytes()
    }
}

/// `bound`'s capacities on a `w` x `h` grid: everything a placement
/// derives from the grid's size, `bound.fragments`, and `bound.active_tiles`.
fn sized(mut bound: GpuBound, w: usize, h: usize) -> GpuBound {
    bound.grid_w = w;
    bound.grid_h = h;
    bound.empty = w == 0 || h == 0;
    let strips = h.div_ceil(STRIP_H);
    let tiles_per_strip = w.div_ceil(TILE_W);
    let total_tiles = strips * tiles_per_strip;
    let active_tiles = total_tiles.min(bound.fragments).min(bound.active_tiles);
    // Each 16x4 active tile emits at most 2 instances (full/partial runs after
    // demoting full < 8, bridging empty gaps <= 8, and folding P+F+P into one
    // cell with an interior span), and each strip of T tiles with A_s active
    // tiles emits at most 2*A_s + 2*min(A_s + 1, T - A_s) <= 2*T instances
    // across active tiles and empty-tile solid spans.
    let instance_cap = (2 * total_tiles).min(4 * active_tiles + 2 * strips);
    // Each active tile writes at most tile_w <= 16 texel words (64 bytes), and
    // each strip writes at most w texel words (4 * w bytes), already including
    // per-cell 4-byte word rounding since ceil(k * sh / 4) <= k for sh in 1..=4.
    let texel_words = (active_tiles * TILE_W).min(strips * w);
    bound.texels = texel_words * 4;
    bound.cell_cap = (2 * active_tiles).min(instance_cap);
    bound.instance_cap = instance_cap;
    bound
}

/// A retained GPU coverage entry's identity (water-rs/waterui#3081):
/// the path content, the raster's 2x2 and translation fraction as the
/// f32 the kernels run on, the surface, and — for coverage the surface
/// clips — the integer offset as well. Compared field for field: two
/// placements share an entry exactly when the kernels would generate
/// the same coverage for both.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CoverageKey {
    content: u64,
    linear: [u32; 4],
    fraction: [u32; 2],
    surface: [u32; 2],
    offset: Option<[i32; 2]>,
}

impl CoverageKey {
    /// The key of `content` generated under `raster`, whose translation
    /// splits into the integer `offset` and the fraction the kernels
    /// see. `exact` keeps the offset in the key, for coverage the surface
    /// clips; otherwise every integer offset shares the entry.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the kernels run on f32 coefficients and i32 offsets"
    )]
    pub fn new(
        content: u64,
        raster: Affine,
        offset: Vec2,
        surface: (u32, u32),
        exact: bool,
    ) -> Self {
        let [xx, yx, xy, yy, tx, ty] = raster.as_coeffs();
        Self {
            content,
            linear: [xx, yx, xy, yy].map(|v| (v as f32).to_bits()),
            fraction: [tx - offset.x, ty - offset.y].map(|v| (v as f32).to_bits()),
            surface: surface.into(),
            offset: exact.then_some([offset.x as i32, offset.y as i32]),
        }
    }

    /// The path content the key was made for.
    pub const fn content(&self) -> u64 {
        self.content
    }

    /// The target surface size in pixels.
    pub const fn surface(&self) -> [u32; 2] {
        self.surface
    }

    /// The quantized `f32` bits of the 2x2 linear transform `[xx, yx, xy, yy]`.
    pub const fn linear(&self) -> [u32; 4] {
        self.linear
    }
}

/// Emits `coverage` as spans and atlas cells: one cell when the grid is
/// small, otherwise strips of [`STRIP_H`] rows, each split into full-column
/// spans and cells by [`partition`]'s least byte cost.
///
/// Pure CPU work: the emission and, per cell, its `(w, h, texels)` — the
/// returned cells' `x`/`y` stay zero until the render thread stores them
/// with [`Atlas::store_path`]. Cell order in `cells` matches the per-cell
/// rasters in the second return value index for index. Each raster's
/// texels are appended to `arena`, which the caller owns until the atlas
/// upload has consumed them.
#[expect(clippy::cast_possible_truncation)]
#[expect(clippy::cast_precision_loss)]
pub fn emit(
    coverage: &Coverage,
    arena: &mut Vec<u8>,
) -> Result<(PathEmit, Vec<CellTexels>), RenderError> {
    let mut out = PathEmit::default();
    let mut rasters = Vec::new();
    let mut reserve = coverage.data.len();
    if coverage.w as f64 <= SMALL_BBOX && coverage.h as f64 <= SMALL_BBOX {
        make_cell(
            &mut |r, columns, arena| {
                arena.extend(
                    coverage.data[r * coverage.w..][columns]
                        .iter()
                        .copied()
                        .map(raster::texel),
                );
            },
            0,
            [
                coverage.x as f32,
                coverage.y as f32,
                (coverage.x + coverage.w as f64) as f32,
                (coverage.y + coverage.h as f64) as f32,
            ],
            coverage.w,
            coverage.h,
            0..0,
            &mut out.cells,
            &mut rasters,
            arena,
            &mut reserve,
        )?;
    } else {
        let mut columns = Vec::new();
        for sy in (0..coverage.h).step_by(STRIP_H) {
            let sh = STRIP_H.min(coverage.h - sy);
            emit_strip(
                &coverage.data[sy * coverage.w..(sy + sh) * coverage.w],
                coverage.w,
                coverage.x,
                coverage.y,
                sy,
                sh,
                &mut columns,
                &mut out,
                &mut rasters,
                arena,
                &mut reserve,
            )?;
        }
    }
    Ok((out, rasters))
}

/// One cell's `w` × `h` coverage rect streamed a row at a time into
/// `R8` texels appended to `arena`, plus its [`PathCell`] record
/// with `rect` in device space and `interior` its full columns from `x`.
/// `reserve` is the emission's pending reservation: its grid area before
/// the first cell, zero after.
#[expect(clippy::too_many_arguments)]
fn make_cell<F: FnMut(usize, std::ops::Range<usize>, &mut Vec<u8>)>(
    append_row: &mut F,
    x: usize,
    rect: [f32; 4],
    w: usize,
    h: usize,
    interior: std::ops::Range<usize>,
    cells: &mut Vec<PathCell>,
    rasters: &mut Vec<CellTexels>,
    arena: &mut Vec<u8>,
    reserve: &mut usize,
) -> Result<(), RenderError> {
    let (Ok(w32), Ok(h32)) = (u32::try_from(w), u32::try_from(h)) else {
        return Err(RenderError::AtlasFull);
    };
    // The emission's first cell reserves its whole grid area, which bounds
    // every later cell of the emission: one growth per emitted path.
    // Reserving each cell instead grows the arena by doubling and makes
    // more reallocations than one per path.
    arena.reserve(std::mem::take(reserve));
    let start = arena.len();
    for row in 0..h {
        append_row(row, x..x + w, arena);
    }
    rasters.push((w32, h32, start..arena.len()));
    cells.push(PathCell {
        rect,
        x: 0,
        y: 0,
        // Filled by `Atlas::place_path` on the render thread.
        slot: 0,
        interior: u32::from(u16::try_from(interior.start).map_err(|_| RenderError::AtlasFull)?)
            | (u32::from(u16::try_from(interior.end).map_err(|_| RenderError::AtlasFull)?) << 16),
    });
    Ok(())
}

/// Emits one dense band — `sh * w` coverage values for the `sy`-anchored
/// band of a grid at `cov_x, cov_y` — through [`emit_runs`]. `columns`
/// is the emission's classification scratch, `reserve` its pending
/// reservation (see [`make_cell`]).
#[expect(clippy::too_many_arguments)]
fn emit_strip(
    strip: &[f32],
    w: usize,
    cov_x: f64,
    cov_y: f64,
    sy: usize,
    sh: usize,
    columns: &mut Vec<u8>,
    out: &mut PathEmit,
    rasters: &mut Vec<CellTexels>,
    arena: &mut Vec<u8>,
    reserve: &mut usize,
) -> Result<(), RenderError> {
    dense_columns(strip, w, sh, columns);
    emit_runs(
        &mut Columns(columns),
        (cov_x, cov_y, sy, sh),
        &mut |r, columns, arena| {
            arena.extend(strip[r * w..][columns].iter().copied().map(raster::texel));
        },
        out,
        rasters,
        arena,
        reserve,
    )
}

/// `emit_strip`'s sparse twin: the band arrives as per-row `(end_column,
/// coverage)` runs, and only cells materialize texels.
#[expect(clippy::too_many_arguments)]
fn emit_strip_sparse(
    coverage: &[(u32, f32)],
    ends: &[usize],
    w: usize,
    cov_x: f64,
    cov_y: f64,
    sy: usize,
    runs: &mut Vec<Run>,
    out: &mut PathEmit,
    rasters: &mut Vec<CellTexels>,
    arena: &mut Vec<u8>,
    reserve: &mut usize,
) -> Result<(), RenderError> {
    sparse_runs(coverage, ends, w, runs);
    emit_runs(
        runs.as_mut_slice(),
        (cov_x, cov_y, sy, ends.len()),
        &mut |r, columns, arena| {
            let row = &coverage[if r == 0 { 0 } else { ends[r - 1] }..ends[r]];
            let first = row.partition_point(|&(end, _)| end as usize <= columns.start);
            let mut x = columns.start;
            for &(end, coverage) in &row[first..] {
                let end = (end as usize).min(columns.end);
                arena.resize(arena.len() + end - x, raster::texel(coverage));
                x = end;
                if x == columns.end {
                    break;
                }
            }
        },
        out,
        rasters,
        arena,
        reserve,
    )
}

/// Emits a band's class runs as [`partition`] splits them: a span for
/// each full segment, a cell for every other, its rows streamed in by
/// `append_row`. `band` is the grid origin, the band's first row and its
/// height. A cell's widest full run, the leftmost of equals, is its
/// interior.
#[expect(clippy::cast_possible_truncation)]
#[expect(clippy::cast_precision_loss)]
fn emit_runs<R: Runs + ?Sized, F: FnMut(usize, std::ops::Range<usize>, &mut Vec<u8>)>(
    runs: &mut R,
    band: (f64, f64, usize, usize),
    append_row: &mut F,
    out: &mut PathEmit,
    rasters: &mut Vec<CellTexels>,
    arena: &mut Vec<u8>,
    reserve: &mut usize,
) -> Result<(), RenderError> {
    let (cov_x, cov_y, sy, sh) = band;
    partition(runs, sh);
    let top = (cov_y + sy as f64) as f32;
    let bottom = (cov_y + (sy + sh) as f64) as f32;
    let rect = |start: u32, end: u32| {
        [
            (cov_x + f64::from(start)) as f32,
            top,
            (cov_x + f64::from(end)) as f32,
            bottom,
        ]
    };
    let mut at = runs.first();
    while let Some(head) = at {
        let (start, head_end) = runs.columns(head);
        match runs.mark(head).link() {
            Link::SKIP => {}
            Link::SPAN => out.spans.push(rect(start, head_end)),
            Link::HEAD => {
                let mut last = head;
                let mut interior = 0..0;
                loop {
                    let columns = runs.columns(last);
                    if runs.mark(last).class() == Class::FULL
                        && columns.1 - columns.0 > interior.end - interior.start
                    {
                        interior = columns.0..columns.1;
                    }
                    match runs.next(last) {
                        Some(next) if runs.mark(next).link() == Link::CELL => last = next,
                        _ => break,
                    }
                }
                let end = runs.columns(last).1;
                let interior = if interior.is_empty() {
                    0..0
                } else {
                    (interior.start - start) as usize..(interior.end - start) as usize
                };
                make_cell(
                    append_row,
                    start as usize,
                    rect(start, end),
                    (end - start) as usize,
                    sh,
                    interior,
                    &mut out.cells,
                    rasters,
                    arena,
                    reserve,
                )?;
                at = runs.next(last);
                continue;
            }
            _ => unreachable!("a cell's runs follow its head"),
        }
        at = runs.next(head);
    }
    Ok(())
}

/// What the atlas stores for one band column, judged by comparing its
/// coverage against the quantization's steps ([`raster::TEXEL_NONZERO`],
/// [`raster::TEXEL_FULL`]): coverage that [`raster::texel`] rounds away,
/// such as floating-point residue, never moves the partition.
/// The value is the class's bits in a [`Mark`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Class(u8);

impl Class {
    /// Every texel is 0.
    const EMPTY: Self = Self(0);
    /// Every texel is `u8::MAX`.
    const FULL: Self = Self(1);
    /// Anything else.
    const PARTIAL: Self = Self(2);

    /// The class of a column whose rows are all `empty`, or all `full`.
    const fn new(empty: bool, full: bool) -> Self {
        if empty {
            Self::EMPTY
        } else if full {
            Self::FULL
        } else {
            Self::PARTIAL
        }
    }

    /// Folds one coverage value into a column's `(empty, full)` state.
    fn fold((empty, full): (bool, bool), v: f32) -> (bool, bool) {
        (
            empty && v < raster::TEXEL_NONZERO,
            full && v >= raster::TEXEL_FULL,
        )
    }
}

/// What a run became in the band's cheapest emission. The forward pass
/// of [`partition`] sets `SKIP`, `SPAN` or `CELL` on each run as the end
/// of the cheapest prefix; the backward pass then marks the first run of
/// every chosen cell `HEAD` and the rest of it `CELL`, so the emission
/// walk reads each cell as a `HEAD` and the `CELL` runs after it. The
/// value is the link's bits in a [`Mark`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Link(u8);

impl Link {
    /// The run is empty and emits nothing.
    const SKIP: Self = Self(0);
    /// The run is full and emits a span.
    const SPAN: Self = Self(1);
    /// The run is part of a cell that starts at an earlier run.
    const CELL: Self = Self(2);
    /// The run starts a cell.
    const HEAD: Self = Self(3);
}

/// A run's state in five bits: its [`Class`] in bits 0–1, its [`Link`]
/// in bits 2–3 and [`Mark::OPENS`] in bit 4.
#[derive(Clone, Copy, Debug)]
struct Mark(u8);

impl Mark {
    /// The bits a mark uses.
    const BITS: u32 = 5;
    /// The mask of those bits.
    const MASK: u8 = (1 << Self::BITS) - 1;
    /// Set by [`partition`] on a run that became the cheapest cell start
    /// so far: the cell that ends at any later run starts at the nearest
    /// run carrying it.
    const OPENS: u8 = 1 << 4;

    /// A run of `class` that the partition has not reached.
    const fn new(class: Class) -> Self {
        Self(class.0)
    }

    /// The run's class.
    const fn class(self) -> Class {
        Class(self.0 & 0b11)
    }

    /// What the run became; `SKIP` until [`partition`] sets it.
    const fn link(self) -> Link {
        Link(self.0 >> 2 & 0b11)
    }

    /// The mark with `link`, keeping its class and flag.
    const fn with_link(self, link: Link) -> Self {
        Self(self.0 & !0b1100 | link.0 << 2)
    }

    /// Whether the mark carries [`Mark::OPENS`].
    const fn opens(self) -> bool {
        self.0 & Self::OPENS != 0
    }

    /// The mark with [`Mark::OPENS`].
    const fn with_opens(self) -> Self {
        Self(self.0 | Self::OPENS)
    }
}

/// A band's class runs, maximal ranges of equal-class columns, as
/// [`partition`] and [`emit_runs`] walk them. `At` names one run.
trait Runs {
    /// A run's position.
    type At: Copy + PartialEq;

    /// The band's first run.
    fn first(&self) -> Option<Self::At>;
    /// The band's last run.
    fn last(&self) -> Option<Self::At>;
    /// The run after `at`.
    fn next(&self, at: Self::At) -> Option<Self::At>;
    /// The run before `at`.
    fn prev(&self, at: Self::At) -> Option<Self::At>;
    /// The run's columns, `(start, end)`.
    fn columns(&self, at: Self::At) -> (u32, u32);
    /// The run's mark.
    fn mark(&self, at: Self::At) -> Mark;
    /// Replaces the run's mark; its class stays.
    fn set_mark(&mut self, at: Self::At, mark: Mark);
}

/// A sparse band's run, ending at column [`Run::end`]: it starts where
/// the run before it ends, or at column 0. The record is one word, the
/// end column above the run's [`Mark`].
#[derive(Clone, Copy, Debug)]
struct Run(u32);

impl Run {
    /// The columns a run's end can name; [`sparse_runs`] checks its
    /// band against it once.
    const END_LIMIT: u32 = 1 << (u32::BITS - Mark::BITS);

    /// The record of a run ending at `end`, below [`Run::END_LIMIT`],
    /// with `mark`.
    fn new(end: u32, mark: Mark) -> Self {
        Self(end << Mark::BITS | u32::from(mark.0))
    }

    /// The column the run ends at.
    const fn end(self) -> u32 {
        self.0 >> Mark::BITS
    }

    /// The run's mark.
    #[expect(clippy::cast_possible_truncation, reason = "the mark is the low bits")]
    const fn mark(self) -> Mark {
        Mark(self.0 as u8 & Mark::MASK)
    }
}

/// One record per run, `At` its index.
#[expect(
    clippy::inline_always,
    reason = "a call per run step is most of the partition's cost; the steps must fold into the walk"
)]
impl Runs for [Run] {
    type At = usize;

    #[inline(always)]
    fn first(&self) -> Option<usize> {
        (!self.is_empty()).then_some(0)
    }

    #[inline(always)]
    fn last(&self) -> Option<usize> {
        self.len().checked_sub(1)
    }

    #[inline(always)]
    fn next(&self, at: usize) -> Option<usize> {
        (at + 1 < self.len()).then_some(at + 1)
    }

    #[inline(always)]
    fn prev(&self, at: usize) -> Option<usize> {
        at.checked_sub(1)
    }

    #[inline(always)]
    fn columns(&self, at: usize) -> (u32, u32) {
        (
            at.checked_sub(1).map_or(0, |prev| self[prev].end()),
            self[at].end(),
        )
    }

    #[inline(always)]
    fn mark(&self, at: usize) -> Mark {
        self[at].mark()
    }

    #[inline(always)]
    fn set_mark(&mut self, at: usize, mark: Mark) {
        self[at] = Run::new(self[at].end(), mark);
    }
}

/// A dense band's runs kept in its column bytes: a run of `L` columns
/// owns its `L` bytes. Its first byte holds the run's [`Mark`] in bits
/// 0–4 and a length code in bits 5–7, `L` when it is below 8 and 0
/// otherwise; its last byte holds the same code. A run of 8 or more
/// columns stores `L` as a 24-bit little-endian value in its second to
/// fourth bytes and again in the three bytes before its last, which
/// never overlap. `At` is the run's `(start, end)` columns, and stepping
/// reads a length, so the runs cost one byte per column and no scan.
struct Columns<'a>(&'a mut [u8]);

#[expect(
    clippy::inline_always,
    reason = "a call per run step is most of the partition's cost; the steps must fold into the walk"
)]
impl Columns<'_> {
    /// The bits below a run's length code.
    const CODE_SHIFT: u32 = Mark::BITS;
    /// Runs at least this long store their length in their bytes.
    const LONG: u32 = 1 << (u8::BITS - Self::CODE_SHIFT);

    /// Records a run of `class` over columns `start..end`.
    #[inline(always)]
    fn tag(&mut self, start: u32, end: u32, class: Class) {
        let (s, e) = (start as usize, end as usize);
        let len = end - start;
        let code = if len < Self::LONG {
            u8::try_from(len).expect("a short run's length fits its code") << Self::CODE_SHIFT
        } else {
            assert!(len < 1 << 24, "a dense band is narrower than 2^24 columns");
            self.store(s + 1, len);
            self.store(e - 4, len);
            0
        };
        self.0[e - 1] = code;
        self.0[s] = code | Mark::new(class).0;
    }

    /// The length code at column `x`.
    #[inline(always)]
    fn code(&self, x: usize) -> u32 {
        u32::from(self.0[x] >> Self::CODE_SHIFT)
    }

    /// Stores the 24-bit `len` from column `x`.
    #[inline(always)]
    const fn store(&mut self, x: usize, len: u32) {
        let [a, b, c, _] = len.to_le_bytes();
        self.0[x] = a;
        self.0[x + 1] = b;
        self.0[x + 2] = c;
    }

    /// The 24-bit length stored from column `x`.
    #[inline(always)]
    const fn stored(&self, x: usize) -> u32 {
        u32::from_le_bytes([self.0[x], self.0[x + 1], self.0[x + 2], 0])
    }

    /// The end of the run starting at column `start`.
    #[inline(always)]
    fn end_of(&self, start: u32) -> u32 {
        let s = start as usize;
        start
            + match self.code(s) {
                0 => self.stored(s + 1),
                len => len,
            }
    }

    /// The start of the run ending at column `end`.
    #[inline(always)]
    fn start_of(&self, end: u32) -> u32 {
        let last = end as usize - 1;
        end - match self.code(last) {
            0 => self.stored(last - 3),
            len => len,
        }
    }
}

#[expect(
    clippy::inline_always,
    reason = "a call per run step is most of the partition's cost; the steps must fold into the walk"
)]
impl Runs for Columns<'_> {
    type At = (u32, u32);

    #[inline(always)]
    fn first(&self) -> Option<(u32, u32)> {
        (!self.0.is_empty()).then(|| (0, self.end_of(0)))
    }

    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a band is at most a surface wide"
    )]
    fn last(&self) -> Option<(u32, u32)> {
        let end = self.0.len() as u32;
        (end > 0).then(|| (self.start_of(end), end))
    }

    #[inline(always)]
    fn next(&self, (_, end): (u32, u32)) -> Option<(u32, u32)> {
        ((end as usize) < self.0.len()).then(|| (end, self.end_of(end)))
    }

    #[inline(always)]
    fn prev(&self, (start, _): (u32, u32)) -> Option<(u32, u32)> {
        (start > 0).then(|| (self.start_of(start), start))
    }

    #[inline(always)]
    fn columns(&self, at: (u32, u32)) -> (u32, u32) {
        at
    }

    #[inline(always)]
    fn mark(&self, (start, _): (u32, u32)) -> Mark {
        Mark(self.0[start as usize] & Mark::MASK)
    }

    #[inline(always)]
    fn set_mark(&mut self, (start, _): (u32, u32), mark: Mark) {
        let byte = &mut self.0[start as usize];
        *byte = *byte & !Mark::MASK | mark.0;
    }
}

/// Appends the columns up to `end` as `class`, extending the last run
/// when it has the same class.
fn push_run(runs: &mut Vec<Run>, end: u32, class: Class) {
    match runs.last_mut() {
        Some(run) if run.mark().class() == class => *run = Run::new(end, run.mark()),
        _ => runs.push(Run::new(end, Mark::new(class))),
    }
}

/// Splits a dense band of `w` columns and `sh` rows into class runs,
/// kept in `columns` as [`Columns`] describes.
fn dense_columns(strip: &[f32], w: usize, sh: usize, columns: &mut Vec<u8>) {
    columns.clear();
    columns.resize(w, 0);
    let mut columns = Columns(columns);
    let width = u32::try_from(w).expect("a band is at most a surface wide");
    let mut run = None;
    for x in 0..width {
        let mut state = (true, true);
        for row in 0..sh {
            state = Class::fold(state, strip[row * w + x as usize]);
        }
        let class = Class::new(state.0, state.1);
        match run {
            Some((_, current)) if current == class => {}
            Some((start, current)) => {
                columns.tag(start, x, current);
                run = Some((x, class));
            }
            None => run = Some((x, class)),
        }
    }
    if let Some((start, class)) = run {
        columns.tag(start, width, class);
    }
}

/// Splits a sparse band into class runs. Each row's constant-coverage
/// runs end at column `w`; the band's columns split wherever any row's
/// run ends, and every column between two splits shares one class.
fn sparse_runs(coverage: &[(u32, f32)], ends: &[usize], w: usize, runs: &mut Vec<Run>) {
    runs.clear();
    // `ends[r]` bounds row `r`'s runs; the cursors index the flat buffer
    // absolutely and a row's runs always end at column `w`, so no cursor
    // can read past its row.
    let mut cursors = [0usize; STRIP_H];
    let mut base = 0;
    for (cursor, &end) in cursors.iter_mut().zip(ends) {
        *cursor = base;
        base = end;
    }
    let cursors = &mut cursors[..ends.len()];
    let w = u32::try_from(w).expect("a band is at most a surface wide");
    assert!(w < Run::END_LIMIT, "a band's columns fit a run's end");
    let mut pos = 0;
    while pos < w {
        let mut next = w;
        let mut state = (true, true);
        for &cursor in &*cursors {
            let (end, v) = coverage[cursor];
            next = next.min(end);
            state = Class::fold(state, v);
        }
        push_run(runs, next, Class::new(state.0, state.1));
        pos = next;
        for cursor in cursors.iter_mut() {
            if coverage[*cursor].0 == next {
                *cursor += 1;
            }
        }
    }
}

/// What the partition charges for one instance, as a multiple of
/// `size_of::<Instance>()` (numerator, denominator), against one byte per
/// stored texel. It trades two per-frame costs: every instance is
/// replayed into the frame's instance list, and every stored texel —
/// a bridged gap's zeros included — is a fragment the GPU shades. Too
/// light, a band splits into more instances than replay can afford; too
/// heavy, cells bridge gaps wide enough to cost GPU time. 3.5 is where
/// both stay at or below the classification it replaces.
const INSTANCE_WEIGHT: (u32, u32) = (7, 2);

/// The byte cost the partition charges for one instance.
#[expect(
    clippy::cast_possible_truncation,
    reason = "an instance is a few hundred bytes"
)]
const INSTANCE_BYTES: u32 = size_of::<Instance>() as u32 * INSTANCE_WEIGHT.0 / INSTANCE_WEIGHT.1;

/// Chooses the band's emission with the least byte cost: every instance
/// costs [`INSTANCE_BYTES`], and every texel a cell stores its byte in
/// the atlas, so a cell costs `instance + sh · width`. An empty gap
/// emits nothing and a full run outside a cell is a span, so a gap is
/// bridged, and a full run carried as texels, exactly when that is
/// cheaper than the instances a split would add.
///
/// A cell from run `j` through run `k` costs `before_j − sh · start_j +
/// instance + sh · end_k`, so the cheapest cell ending at `k` starts at
/// the running minimum of `before_j − sh · start_j` over non-empty runs,
/// and one pass solves the band. Each run that lowers the minimum
/// carries [`Mark::OPENS`], so a cell ending at `k` starts at the
/// nearest such run at or before `k`; the backward pass marks each
/// emitted cell from there.
fn partition<R: Runs + ?Sized>(runs: &mut R, sh: usize) {
    let sh = i64::from(u32::try_from(sh).expect("a band is at most STRIP_H rows"));
    let instance = i64::from(INSTANCE_BYTES);
    // The cheapest cell start so far, as `before_j − sh · start_j`.
    let mut open: Option<i64> = None;
    // The least byte cost of emitting every run before the current one.
    let mut before = 0;
    let mut at = runs.first();
    while let Some(run) = at {
        let (start, end) = runs.columns(run);
        let mut mark = runs.mark(run);
        let (cost, link) = if mark.class() == Class::EMPTY {
            // A cell never starts or ends on a gap.
            (before, Link::SKIP)
        } else {
            let here = before - sh * i64::from(start);
            let best = match open {
                Some(best) if best <= here => best,
                _ => {
                    mark = mark.with_opens();
                    *open.insert(here)
                }
            };
            let cell = best + instance + sh * i64::from(end);
            let span = before + instance;
            if mark.class() == Class::FULL && span <= cell {
                (span, Link::SPAN)
            } else {
                (cell, Link::CELL)
            }
        };
        runs.set_mark(run, mark.with_link(link));
        before = cost;
        at = runs.next(run);
    }
    let mut at = runs.last();
    while let Some(last) = at {
        let link = runs.mark(last).link();
        at = match link {
            Link::SKIP | Link::SPAN => runs.prev(last),
            Link::CELL => {
                let mut from = last;
                while !runs.mark(from).opens() {
                    let Some(prev) = runs.prev(from) else {
                        unreachable!("a cell ends at or after the run that opened it")
                    };
                    from = prev;
                }
                runs.set_mark(from, runs.mark(from).with_link(Link::HEAD));
                let mut run = from;
                while run != last {
                    let Some(next) = runs.next(run) else {
                        unreachable!("a cell's runs reach its last")
                    };
                    run = next;
                    runs.set_mark(run, runs.mark(run).with_link(Link::CELL));
                }
                runs.prev(from)
            }
            _ => unreachable!("the forward pass marks no heads"),
        };
    }
}

/// A stable hash of a shape's field bits, for strokes of non-path shapes
/// which have no element list to hash.
fn hash_shape_fields(hasher: &mut impl Hasher, shape: &ShapeData) {
    fn v(hasher: &mut impl Hasher, x: f64) {
        x.to_bits().hash(hasher);
    }
    fn rect(hasher: &mut impl Hasher, r: &Rect) {
        v(hasher, r.x0);
        v(hasher, r.y0);
        v(hasher, r.x1);
        v(hasher, r.y1);
    }
    match shape {
        ShapeData::Rect(r) => {
            0u8.hash(hasher);
            rect(hasher, r);
        }
        ShapeData::RoundedRect(rr) => {
            1u8.hash(hasher);
            rect(hasher, &rr.rect());
            let radii = rr.radii();
            v(hasher, radii.top_left);
            v(hasher, radii.top_right);
            v(hasher, radii.bottom_right);
            v(hasher, radii.bottom_left);
        }
        ShapeData::Continuous(c) => {
            2u8.hash(hasher);
            rect(hasher, &c.rect);
            let radii = c.radii;
            v(hasher, radii.top_left);
            v(hasher, radii.top_right);
            v(hasher, radii.bottom_right);
            v(hasher, radii.bottom_left);
            v(hasher, c.smoothing);
        }
        ShapeData::Circle(c) => {
            3u8.hash(hasher);
            v(hasher, c.center.x);
            v(hasher, c.center.y);
            v(hasher, c.radius);
        }
        ShapeData::Ellipse(e) => {
            4u8.hash(hasher);
            let center = e.center();
            let radii = e.radii();
            v(hasher, center.x);
            v(hasher, center.y);
            v(hasher, radii.x);
            v(hasher, radii.y);
            v(hasher, e.rotation());
        }
        ShapeData::Line(l) => {
            5u8.hash(hasher);
            v(hasher, l.p0.x);
            v(hasher, l.p0.y);
            v(hasher, l.p1.x);
            v(hasher, l.p1.y);
        }
        ShapeData::Path { elements, rule } => {
            6u8.hash(hasher);
            (*rule as u8).hash(hasher);
            hash_elements_into(hasher, elements);
        }
    }
}

/// A stable hash of a stroked draw: the outline's source shape plus every
/// stroke parameter and the local flatten tolerance, tagged so it never
/// collides with a fill of the same geometry.
pub fn hash_stroke(shape: &ShapeData, stroke: &kurbo::Stroke, tolerance: f64) -> u64 {
    let mut hasher = FxHasher::default();
    stroke_into(&mut hasher, shape, stroke, tolerance);
    hasher.finish()
}

/// Scale-independent semantic hash of a stroked shape for GPU coverage
/// retention, where `CoverageKey` already carries the raster's linear 2×2.
pub fn hash_stroke_identity(shape: &ShapeData, stroke: &kurbo::Stroke) -> u64 {
    let mut hasher = FxHasher::default();
    stroke_prefix_into(&mut hasher, shape, stroke);
    hasher.write(&stroke.dash_offset.to_bits().to_ne_bytes());
    hasher.finish()
}

fn stroke_prefix_into(hasher: &mut impl Hasher, shape: &ShapeData, stroke: &kurbo::Stroke) {
    2u64.hash(hasher);
    hash_shape_fields(hasher, shape);
    // The original field sequence, coalesced into native-endian byte writes.
    let mut style = [0; 27];
    style[..8].copy_from_slice(&stroke.width.to_bits().to_ne_bytes());
    style[8] = stroke.join as u8;
    style[9..17].copy_from_slice(&stroke.miter_limit.to_bits().to_ne_bytes());
    style[17] = stroke.start_cap as u8;
    style[18] = stroke.end_cap as u8;
    style[19..].copy_from_slice(&(stroke.dash_pattern.len() as u64).to_ne_bytes());
    hasher.write(&style);
    hasher.write(bytemuck::cast_slice(stroke.dash_pattern.as_slice()));
}

fn stroke_into(
    hasher: &mut impl Hasher,
    shape: &ShapeData,
    stroke: &kurbo::Stroke,
    tolerance: f64,
) {
    stroke_prefix_into(hasher, shape, stroke);
    let mut tail = [0; 16];
    tail[..8].copy_from_slice(&stroke.dash_offset.to_bits().to_ne_bytes());
    tail[8..].copy_from_slice(&tolerance.to_bits().to_ne_bytes());
    hasher.write(&tail);
}

/// A stable hash of a local path's element list, tagged by draw mode so a
/// fill, an even-odd fill and a stroke of the same outline never collide.
pub fn hash_elements(elements: &[PathEl], tag: u64) -> u64 {
    let mut hasher = FxHasher::default();
    tag.hash(&mut hasher);
    hash_elements_into(&mut hasher, elements);
    hasher.finish()
}

fn hash_elements_into(hasher: &mut impl Hasher, elements: &[PathEl]) {
    fn point(bytes: &mut [u8], disc: u8, p: Point) {
        bytes[0] = disc;
        bytes[1..9].copy_from_slice(&p.x.to_bits().to_ne_bytes());
        bytes[9..17].copy_from_slice(&p.y.to_bits().to_ne_bytes());
    }
    for chunk in elements.chunks(8) {
        let mut bytes = [0; 8 * 51];
        let mut used = 0;
        for el in chunk {
            let bytes = &mut bytes[used..used + 51];
            let len = match el {
                PathEl::MoveTo(p) => {
                    point(&mut bytes[..17], 0, *p);
                    17
                }
                PathEl::LineTo(p) => {
                    point(&mut bytes[..17], 1, *p);
                    17
                }
                PathEl::QuadTo(c, p) => {
                    point(&mut bytes[..17], 2, *c);
                    point(&mut bytes[17..34], 2, *p);
                    34
                }
                PathEl::CurveTo(c0, c1, p) => {
                    point(&mut bytes[..17], 3, *c0);
                    point(&mut bytes[17..34], 3, *c1);
                    point(&mut bytes[34..], 3, *p);
                    51
                }
                PathEl::ClosePath => {
                    bytes[0] = 4;
                    1
                }
            };
            used += len;
        }
        hasher.write(&bytes[..used]);
    }
}

/// A path draw's cache key and placement.
#[derive(Clone, Copy, Debug)]
pub struct Placement {
    /// Cache key: content hash + matrix + subpixel translation + surface.
    pub key: u64,
    /// The transform to rasterize under: the true 2x2 and the translation's
    /// fractional part.
    pub raster: Affine,
    /// The integer translation the cache's stored rects are relative to.
    pub offset: Vec2,
}

impl Placement {
    /// Offset-specific identity is only needed after the translation-independent
    /// lookup misses, or for coverage clipped by the surface.
    #[expect(clippy::cast_possible_truncation)]
    pub fn key_exact(self) -> u64 {
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&self.key.to_ne_bytes());
        bytes[8..16].copy_from_slice(&(self.offset.x as i64).to_ne_bytes());
        bytes[16..].copy_from_slice(&(self.offset.y as i64).to_ne_bytes());
        let mut hasher = FxHasher::default();
        hasher.write(&bytes);
        hasher.finish()
    }
}

/// Builds the [`Placement`] for a draw under `transform` on a
/// `surface`-pixel target. The key holds the 2x2, the translation's
/// fractional part and the surface size, so identical geometry at different
/// integer translations replays the same emission.
#[expect(clippy::cast_possible_truncation)]
#[expect(
    clippy::many_single_char_names,
    reason = "a..f are the conventional affine coefficient names"
)]
pub fn placement(content_hash: u64, transform: Affine, surface: (u32, u32)) -> Placement {
    let [a, b, c, d, e, f] = transform.as_coeffs();
    let ix = e.floor();
    let iy = f.floor();
    let qx = e - ix;
    let qy = f - iy;
    let mut bytes = [0; 40];
    bytes[..8].copy_from_slice(&content_hash.to_ne_bytes());
    for (dst, value) in bytes[8..32]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([a, b, c, d, qx, qy])
    {
        *dst = (value as f32).to_bits().to_ne_bytes();
    }
    bytes[32..36].copy_from_slice(&surface.0.to_ne_bytes());
    bytes[36..].copy_from_slice(&surface.1.to_ne_bytes());
    let mut hasher = FxHasher::default();
    hasher.write(&bytes);
    let key = hasher.finish();
    Placement {
        key,
        raster: Affine::new([a, b, c, d, ix + qx, iy + qy]),
        offset: Vec2::new(ix, iy),
    }
}

/// Each run's end column and class, in order.
#[cfg(test)]
fn classes<R: Runs + ?Sized>(runs: &R) -> Vec<(u32, Class)> {
    let mut out = Vec::new();
    let mut at = runs.first();
    while let Some(run) = at {
        out.push((runs.columns(run).1, runs.mark(run).class()));
        at = runs.next(run);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_fractional_empty_bounds_stay_empty() {
        let surface = (100.0, 100.0);
        for bbox in [
            Rect::new(101.25, 10.25, 110.25, 20.25),
            Rect::new(10.25, 101.25, 20.25, 110.25),
            Rect::new(101.25, 101.25, 110.25, 110.25),
        ] {
            assert!(grid(bbox, surface).is_none(), "{bbox:?}");
            let path = prepare_gpu(bbox.to_path(0.1).elements(), Affine::IDENTITY, surface);
            assert!(path.bound.empty, "{bbox:?}");
        }
        // A visible subpixel edge and a path surrounding the viewport still draw.
        for bbox in [
            Rect::new(99.75, 10.25, 110.25, 20.25),
            Rect::new(-10.25, -10.25, 110.25, 110.25),
        ] {
            assert!(grid(bbox, surface).is_some(), "{bbox:?}");
            let path = prepare_gpu(bbox.to_path(0.1).elements(), Affine::IDENTITY, surface);
            assert!(!path.bound.empty, "{bbox:?}");
        }
    }

    /// The translation's fraction is rasterized exactly and hashed as f32
    /// bits, not snapped to the 1/4 px grid.
    #[test]
    fn placement_keeps_the_subpixel_translation() {
        let p = placement(7, Affine::translate((10.2, 3.7)), (64, 64));
        let [_, _, _, _, e, f] = p.raster.as_coeffs();
        assert!((e - 10.2).abs() < 1e-9, "e: {e}");
        assert!((f - 3.7).abs() < 1e-9, "f: {f}");
        assert_eq!(p.offset, Vec2::new(10.0, 3.0));
        // Different fractions hash differently...
        assert_ne!(
            p.key,
            placement(7, Affine::translate((10.0, 3.75)), (64, 64)).key
        );
        // ...while an integer-only shift shares the key.
        assert_eq!(
            p.key,
            placement(7, Affine::translate((25.2, 3.7)), (64, 64)).key
        );
    }

    #[test]
    fn a_left_edge_outside_the_window_still_deposits_coverage() {
        // A rect spanning x = -20..6, y = 1..9 on a 10x10 raster: the
        // left edge sits outside the window, but the winding deposit it
        // would make there must still propagate rightward at column 0.
        let segments = [
            (-20.0, 1.0, 6.0, 1.0),
            (6.0, 1.0, 6.0, 9.0),
            (6.0, 9.0, -20.0, 9.0),
            (-20.0, 9.0, -20.0, 1.0),
        ];
        let coverage = rasterize(
            &segments,
            Rect::new(-20.0, 1.0, 6.0, 9.0),
            (10.0, 10.0),
            FillRule::NonZero,
            &mut EmitScratch::new(),
        )
        .expect("the rect intersects the surface");
        assert!(coverage.clipped, "the bbox hangs off the left edge");
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the fixture coordinates are small non-negative integers"
        )]
        let at = |x: usize, y: usize| {
            coverage.data[(y - coverage.y as usize) * coverage.w + (x - coverage.x as usize)]
        };
        for y in 2..8 {
            for x in 0..6 {
                assert!((at(x, y) - 1.0).abs() < 1e-6, "interior ({x}, {y})");
            }
            assert!(at(6, y).abs() < 1e-6, "past the right edge ({x})", x = 6);
        }
    }

    #[test]
    fn a_slanted_edge_entering_from_the_left_covers_below_it() {
        // Triangle (-20, 2) - (6, 2) - (6, 8) - back to (-20, 2): the
        // hypotenuse crosses the left window edge partway down.
        let segments = [
            (-20.0, 2.0, 6.0, 2.0),
            (6.0, 2.0, 6.0, 8.0),
            (6.0, 8.0, -20.0, 2.0),
        ];
        let coverage = rasterize(
            &segments,
            Rect::new(-20.0, 2.0, 6.0, 8.0),
            (10.0, 10.0),
            FillRule::NonZero,
            &mut EmitScratch::new(),
        )
        .expect("the triangle intersects the surface");
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the fixture coordinates are small non-negative integers"
        )]
        let at = |x: usize, y: usize| {
            coverage.data[(y - coverage.y as usize) * coverage.w + (x - coverage.x as usize)]
        };
        // The hypotenuse crosses x = 0 at y = 8 - 6/26 * 6 = 6.615: rows
        // 2..6 it spans entirely at x < 0 are covered from column 0 on.
        for y in 2..6 {
            assert!(
                (at(0, y) - 1.0).abs() < 1e-6,
                "row under the edge: {}",
                at(0, y)
            );
            assert!((at(3, y) - 1.0).abs() < 1e-6, "interior: {}", at(3, y));
        }
        // Above the crossing (device row 7) the hypotenuse runs inside the
        // window, from x = 1.67 at the row bottom to the vertex at
        // (6, 8): coverage ramps up rightward and column 0 lies outside.
        assert!(at(0, 7).abs() < 1e-6, "left of the hypotenuse");
        assert!(at(4, 7) < at(5, 7), "coverage rises toward the vertex");
        assert!(at(5, 7) > 0.5, "rightmost interior column: {}", at(5, 7));
        // Above the triangle is empty.
        assert!(at(3, 1).abs() < 1e-6, "above the triangle");
    }

    #[test]
    fn even_odd_folds_winding_into_a_triangle_wave() {
        // Two identical 4x4 squares drawn twice: winding 2 in the overlap,
        // so even-odd leaves a hole where non-zero fills.
        let mut raster = Raster::new(8, 8);
        for _ in 0..2 {
            for (x0, y0, x1, y1) in [
                (1.0, 1.0, 5.0, 1.0),
                (5.0, 1.0, 5.0, 5.0),
                (5.0, 5.0, 1.0, 5.0),
                (1.0, 5.0, 1.0, 1.0),
            ] {
                raster.draw_line(x0, y0, x1, y1);
            }
        }
        let eo = raster.coverage_rule(FillRule::EvenOdd);
        let nz = raster.coverage_rule(FillRule::NonZero);
        assert!((nz[3 * 8 + 3] - 1.0).abs() < 1e-6);
        assert!(
            eo[3 * 8 + 3].abs() < 1e-6,
            "even-odd hole: {}",
            eo[3 * 8 + 3]
        );
        // Partial coverage folds the same way: half coverage stays half.
        let mut edge = Raster::new(4, 4);
        edge.draw_line(0.5, 0.0, 0.5, 3.0);
        let eo = edge.coverage_rule(FillRule::EvenOdd);
        assert!((eo[0] - 0.5).abs() < 1e-6, "edge: {}", eo[0]);
    }

    /// A 4-row strip `w` columns wide: `partial` ranges at coverage 0.5,
    /// `full` ranges at 1.0, the rest 0.
    fn strip(partial: &[(usize, usize)], full: &[(usize, usize)], w: usize) -> Coverage {
        let mut data = vec![0.0f32; w * STRIP_H];
        for row in data.chunks_exact_mut(w) {
            for &(a, b) in partial {
                row[a..b].fill(0.5);
            }
            for &(a, b) in full {
                row[a..b].fill(1.0);
            }
        }
        Coverage {
            x: 0.0,
            y: 0.0,
            w,
            h: STRIP_H,
            clipped: false,
            data,
        }
    }

    /// An empty gap is carried as zero texels while they cost fewer bytes
    /// than the instance a second cell would, and splits the cell into
    /// two, drawing nothing between them, when they cost more.
    #[test]
    fn a_gap_is_bridged_while_its_texels_cost_less_than_an_instance() {
        let g = INSTANCE_BYTES as usize / STRIP_H;
        let mut arena = Vec::new();
        for (gap, cells) in [(g - 1, 1), (g + 1, 2)] {
            let (emitted, rasters) =
                emit(&strip(&[(0, 3), (3 + gap, 6 + gap)], &[], 2000), &mut arena).unwrap();
            assert_eq!((emitted.cells.len(), emitted.spans.len()), (cells, 0));
            if cells == 1 {
                let stored = 6 + gap;
                assert_eq!(rasters[0].0 as usize, stored);
                for row in arena[rasters[0].2.clone()].chunks_exact(stored) {
                    assert!(
                        row[3..3 + gap].iter().all(|&t| t == 0),
                        "the carried gap is zero coverage"
                    );
                }
            } else {
                assert_eq!(rasters.iter().map(|r| r.0).collect::<Vec<_>>(), [3, 3]);
            }
        }
    }

    /// A full run between partial runs is carried as texels, and is the
    /// cell's interior, while they cost fewer bytes than the two instances
    /// a split adds; wider, it is a span between two cells. A full run
    /// with no partial neighbour is a span.
    #[test]
    fn a_full_run_splits_a_cell_only_when_its_texels_cost_more() {
        let limit = 2 * INSTANCE_BYTES as usize / STRIP_H;
        let mut arena = Vec::new();
        for (f, cells, spans) in [(limit - 6, 1, 0), (limit + 6, 2, 1)] {
            let (emitted, _) = emit(
                &strip(&[(0, 3), (3 + f, 6 + f)], &[(3, 3 + f)], 2000),
                &mut arena,
            )
            .unwrap();
            assert_eq!((emitted.cells.len(), emitted.spans.len()), (cells, spans));
            if cells == 1 {
                assert_eq!(
                    emitted.cells[0].interior,
                    3 | u32::try_from(3 + f).unwrap() << 16
                );
            } else {
                assert_eq!(
                    emitted.spans[0][2] - emitted.spans[0][0],
                    f32::from(u16::try_from(f).unwrap())
                );
                assert!(emitted.cells.iter().all(|cell| cell.interior == 0));
            }
        }
        let (emitted, _) = emit(&strip(&[], &[(10, 20)], 400), &mut arena).unwrap();
        assert_eq!(emitted.spans.len(), 1);
        assert_eq!(emitted.cells.len(), 0);
    }

    /// A column holding only floating-point residue uploads zero texels,
    /// so it classifies empty and the cell starts at the first column the
    /// atlas actually covers.
    #[test]
    fn a_residue_only_column_classifies_empty() {
        let mut coverage = strip(&[(10, 13)], &[], 40);
        for row in coverage.data.as_chunks_mut::<40>().0 {
            row[9] = 6e-14;
        }
        let mut columns = Vec::new();
        dense_columns(&coverage.data, coverage.w, STRIP_H, &mut columns);
        assert_eq!(
            classes(&Columns(&mut columns)),
            [(10, Class::EMPTY), (13, Class::PARTIAL), (40, Class::EMPTY)]
        );
        let mut arena = Vec::new();
        let (emitted, rasters) = emit(&coverage, &mut arena).unwrap();
        assert_eq!(emitted.cells.len(), 1);
        assert_eq!(rasters[0].0, 3, "the cell spans only the uploaded coverage");
    }

    /// A non-finite contour, as `kurbo::dash` emits for a dash that starts
    /// at an open subpath's end, encodes to nothing: the elements and the
    /// bound are those of the path without it (water-rs/waterui#3156).
    #[test]
    fn a_non_finite_contour_encodes_to_nothing() {
        let square = [
            PathEl::MoveTo(Point::new(10.0, 10.0)),
            PathEl::LineTo(Point::new(90.0, 10.0)),
            PathEl::LineTo(Point::new(90.0, 90.0)),
            PathEl::LineTo(Point::new(10.0, 90.0)),
            PathEl::ClosePath,
        ];
        let nan = Point::new(f64::NAN, f64::NAN);
        let mut poisoned = vec![
            PathEl::MoveTo(nan),
            PathEl::LineTo(nan),
            PathEl::CurveTo(nan, nan, nan),
            PathEl::ClosePath,
        ];
        poisoned.extend(square);
        let raster = Affine::scale(1.5);
        let clean = prepare_gpu(&square, raster, (256.0, 256.0));
        let encoded = prepare_gpu(&poisoned, raster, (256.0, 256.0));
        assert_eq!(
            bytemuck::cast_slice::<GpuElement, u32>(&encoded.elements),
            bytemuck::cast_slice::<GpuElement, u32>(&clean.elements),
        );
        let bound = |b: GpuBound| (b.segments, b.bins, b.fragments, b.texels, b.rect);
        assert_eq!(bound(encoded.bound), bound(clean.bound));
    }
}

#[cfg(test)]
mod hash_identity;

#[cfg(test)]
mod route_diff;

#[cfg(test)]
mod emit_eq {
    use super::*;

    #[expect(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn dense_emit(
        segments: &[(f32, f32, f32, f32)],
        bbox: Rect,
        surface: (f64, f64),
        rule: FillRule,
    ) -> (PathEmit, Vec<CellTexels>, Vec<u8>, bool) {
        let (x0, y0, w, h, clipped) = grid(bbox, surface).unwrap();
        let (segments, rule) = resolve(segments, rule);
        let (ox, oy) = (x0 as f32, y0 as f32);
        let mut raster = Raster::new(w, h);
        for &(sx0, sy0, sx1, sy1) in segments.iter() {
            clip_x(
                &mut |a, b, c, d| raster.draw_line(a, b, c, d),
                sx0 - ox,
                sy0 - oy,
                sx1 - ox,
                sy1 - oy,
                w as f32,
            );
        }
        let mut arena = Vec::new();
        let (p, r) = emit(
            &Coverage {
                x: x0,
                y: y0,
                w,
                h,
                clipped,
                data: raster.coverage_rule(rule),
            },
            &mut arena,
        )
        .unwrap();
        (p, r, arena, clipped)
    }

    fn check(
        name: &str,
        segments: &[(f32, f32, f32, f32)],
        bbox: Rect,
        surface: (f64, f64),
        rule: FillRule,
    ) {
        let (dp, dr, darena, dc) = dense_emit(segments, bbox, surface, rule);
        let mut scratch = EmitScratch::new();
        let mut barena = Vec::new();
        let (bp, br, bc) = rasterize_emit(segments, bbox, surface, rule, &mut scratch, &mut barena)
            .unwrap()
            .unwrap();
        assert_eq!(dc, bc, "{name}: clipped");
        assert_eq!(dp.spans.len(), bp.spans.len(), "{name}: span count");
        assert_eq!(dp.spans, bp.spans, "{name}: spans");
        assert_eq!(dp.cells.len(), bp.cells.len(), "{name}: cell count");
        for (i, (a, b)) in dp.cells.iter().zip(bp.cells.iter()).enumerate() {
            assert_eq!(a.rect, b.rect, "{name}: cell {i} rect");
            assert_eq!(a.interior, b.interior, "{name}: cell {i} interior");
        }
        assert_eq!(dr.len(), br.len(), "{name}: raster count");
        for (i, (a, b)) in dr.iter().zip(br.iter()).enumerate() {
            assert_eq!((a.0, a.1), (b.0, b.1), "{name}: texel {i} dims");
            assert_eq!(a.2, b.2, "{name}: texel {i} range");
        }
        assert_eq!(darena, barena, "{name}: arena bytes");
    }

    #[test]
    fn sparse_classification_matches_dense_columns() {
        let mut seed = 11u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            usize::try_from(seed >> 32).unwrap()
        };
        for _ in 0..2_000 {
            let w = next() % 128 + 1;
            let sh = next() % STRIP_H + 1;
            let mut strip = vec![0.0; w * sh];
            let mut runs = Vec::new();
            let mut ends = Vec::new();
            for row in strip.chunks_mut(w) {
                let mut x = 0;
                while x < w {
                    let end = (x + next() % 16 + 1).min(w);
                    // Residue and near-full coverage quantize to 0 and
                    // `u8::MAX`, so they classify with 0.0 and 1.0.
                    let coverage = [0.0, 1.0, 0.25, 6e-14, 0.999][next() % 5];
                    row[x..end].fill(coverage);
                    runs.push((u32::try_from(end).unwrap(), coverage));
                    x = end;
                }
                ends.push(runs.len());
            }
            let mut dense = Vec::new();
            let mut sparse = Vec::new();
            dense_columns(&strip, w, sh, &mut dense);
            sparse_runs(&runs, &ends, w, &mut sparse);
            assert_eq!(classes(&Columns(&mut dense)), classes(sparse.as_slice()));
            let (mut dp, mut sp) = (PathEmit::default(), PathEmit::default());
            let (mut dr, mut sr, mut da, mut sa) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            emit_strip(
                &strip, w, 0.0, 0.0, 0, sh, &mut dense, &mut dp, &mut dr, &mut da, &mut 0,
            )
            .unwrap();
            emit_strip_sparse(
                &runs,
                &ends,
                w,
                0.0,
                0.0,
                0,
                &mut sparse,
                &mut sp,
                &mut sr,
                &mut sa,
                &mut 0,
            )
            .unwrap();
            assert_eq!(dp.spans, sp.spans);
            assert_eq!(dp.cells.len(), sp.cells.len());
            for (a, b) in dp.cells.iter().zip(&sp.cells) {
                assert_eq!(a.rect, b.rect);
                assert_eq!(a.interior, b.interior);
            }
            assert_eq!(dr, sr);
            assert_eq!(da, sa);
        }
    }

    #[expect(clippy::suboptimal_flops)]
    #[expect(clippy::cast_precision_loss)]
    #[test]
    fn banded_emit_matches_dense_emit() {
        let surface = (4096.0, 4096.0);
        // Long thin diagonal stroke spanning many bands (the sparse-bbox shape).
        for (name, slope, off) in [
            ("diag-45", 1.0f32, 10.0f32),
            ("diag-shallow", 0.031, 100.0),
            ("diag-steep", 9.7, 5.5),
            ("diag-neg", -0.13, 400.0),
        ] {
            let x0 = 100.0f32;
            let y0 = off;
            let x1 = 3900.0f32;
            let y1 = off + slope * (x1 - x0);
            let t = 1.5f32; // half-stroke-width for a ~3px stroke
            let segs = [
                (x0, y0 - t, x1, y1 - t),
                (x1, y1 - t, x1, y1 + t),
                (x1, y1 + t, x0, y0 + t),
                (x0, y0 + t, x0, y0 - t),
            ];
            let bbox = Rect::new(
                f64::from(x0),
                f64::from(y0.min(y1)) - 4.0,
                f64::from(x1),
                f64::from(y0.max(y1)) + 4.0,
            );
            for rule in [FillRule::NonZero, FillRule::EvenOdd] {
                check(name, &segs, bbox, surface, rule);
            }
        }
        // A zigzag path crossing many band boundaries with both rules.
        let mut zig = Vec::new();
        let (mut x, mut y) = (40.0f32, 40.0f32);
        for i in 0..40 {
            let (nx, ny) = (x + 173.0, y + if i % 2 == 0 { 61.0 } else { -23.0 });
            zig.push((x, y, nx, ny));
            (x, y) = (nx, ny.max(5.0));
        }
        let bbox = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        check("zigzag", &zig, bbox, surface, FillRule::NonZero);
        // Self-intersecting star under EvenOdd.
        let mut star = Vec::new();
        for i in 0..10 {
            let a0 = i as f32 * 0.628_318_55;
            let a1 = (i as f32 + 4.0) * 0.628_318_55;
            star.push((
                500.0 + 480.0 * a0.cos(),
                500.0 + 480.0 * a0.sin(),
                500.0 + 480.0 * a1.cos(),
                500.0 + 480.0 * a1.sin(),
            ));
        }
        check(
            "star-eo",
            &star,
            Rect::new(0.0, 0.0, 1000.0, 1000.0),
            surface,
            FillRule::EvenOdd,
        );
    }
}
