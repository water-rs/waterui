//! Quantized geometry compiled into normalized, directly indexed visible intervals.

mod intervals;
pub use intervals::Boundary;

use std::sync::Arc;

use waterui_contract::contract_violation;

use super::raster::Edge;

/// The allocation unit of the retained layout: eight bytes.
pub type Word = u64;

/// A tile's side in pixels.
const TILE: f64 = 127.0;
/// Quantization units per pixel: one unit is 1/256 px and an `i16`
/// reaches ±128 px from its tile's origin.
const UNIT: f64 = 256.0;
/// A tile's side in units of 1/256 px.
const TILE_UNITS: i32 = 127 * 256;
/// Placement units per pixel.
pub const ONE: i64 = 1 << 16;

/// A device translation on the 2^-16 px grid. Splitting whole and
/// fractional parts keeps a pair in twelve bytes, including negative values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fixed {
    whole: [i32; 2],
    fraction: [u16; 2],
}

impl Fixed {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounding to the placement grid; low bits are an unsigned fraction"
    )]
    pub fn new(pixels: [f64; 2]) -> Self {
        let units = pixels.map(|v| (v * 65536.0).round() as i64);
        let whole = |v: i64| {
            i32::try_from(v >> 16).unwrap_or_else(|_| {
                let clamped = if v < 0 { i32::MIN } else { i32::MAX };
                contract_violation!(
                    "placement {} px does not fit i32 pixels; it is clamped to {clamped}",
                    v >> 16
                );
                clamped
            })
        };
        Self {
            whole: units.map(whole),
            fraction: units.map(|v| v as u16),
        }
    }

    pub fn units(self) -> [i64; 2] {
        [0, 1].map(|i| (i64::from(self.whole[i]) << 16) + i64::from(self.fraction[i]))
    }

    /// Shifts the whole-pixel X placement by `dx_px` without changing the
    /// subpixel fraction.
    #[inline]
    pub const fn shift_x(mut self, dx_px: i32) -> Self {
        self.whole[0] = self.whole[0].saturating_add(dx_px);
        self
    }
}

/// An edge in placement units. Widening precedes the shift so every
/// representable retained tile can be placed without losing low bits.
#[derive(Clone, Copy, Debug)]
pub struct IntegerEdge {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
    pub top: i64,
    pub bottom: i64,
}

impl IntegerEdge {
    pub fn new(x0: i64, y0: i64, x1: i64, y1: i64) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            top: y0.min(y1),
            bottom: y0.max(y1),
        }
    }
}

impl From<Edge> for IntegerEdge {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "rounding transient mask geometry to U"
    )]
    fn from(e: Edge) -> Self {
        let at = |v: f32| (f64::from(v) * 65536.0).round() as i64;
        Self::new(at(e.x0), at(e.y0), at(e.x1), at(e.y1))
    }
}
/// Interval count, vertical capacities and four coordinate bounds.
const HEAD: usize = 6;

/// A quantized edge: endpoints in 1/256 px relative to its tile's origin.
#[derive(Clone, Copy, Debug)]
struct QEdge {
    x0: i16,
    y0: i16,
    x1: i16,
    y1: i16,
}

impl QEdge {
    /// `[x0, y0, x1, y1]` packed little-endian into one word.
    fn word(self) -> Word {
        u64::from(self.x0.cast_unsigned())
            | u64::from(self.y0.cast_unsigned()) << 16
            | u64::from(self.x1.cast_unsigned()) << 32
            | u64::from(self.y1.cast_unsigned()) << 48
    }
}

/// The decoded edge `[x0, y0, x1, y1]` of the packed word `q` under a
/// tile origin given in units of 1/256 px.
#[expect(
    clippy::cast_possible_truncation,
    reason = "each word field is exactly one i16 lane; the one-rounding \
              conversion is the decode rule"
)]
#[inline]
fn decode_scalar([ox, oy]: [i32; 2], q: Word) -> IntegerEdge {
    let at = |origin: i32, q: i16| i64::from(origin + i32::from(q)) << 8;
    IntegerEdge::new(
        at(ox, q as i16),
        at(oy, (q >> 16) as i16),
        at(ox, (q >> 32) as i16),
        at(oy, (q >> 48) as i16),
    )
}

/// One immutable allocation containing bounds, normalized boundaries and their range index.
#[derive(Clone)]
pub struct EdgeTiles {
    words: Arc<[Word]>,
}

/// Realization scratch, released at the frame boundary.
#[derive(Default)]
pub struct EdgeScratch {
    pub(crate) pts: Vec<cherenkov::kurbo::Point>,
    pub(crate) verts: Vec<cherenkov::kurbo::Point>,
    pub(crate) segs: Vec<(cherenkov::kurbo::Vec2, cherenkov::kurbo::Vec2, f64)>,
    pub(crate) edges: Vec<Edge>,
    decoded: Vec<IntegerEdge>,
    ends: Vec<i64>,
    sweep: super::topology::Sweep,
}

impl std::fmt::Debug for EdgeScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeScratch")
            .field("decoded", &self.decoded)
            .field("ends", &self.ends)
            .field("heap_bytes", &self.heap_bytes())
            .finish_non_exhaustive()
    }
}

impl EdgeScratch {
    pub(crate) fn heap_bytes(&self) -> u64 {
        (self.pts.capacity() * size_of::<cherenkov::kurbo::Point>()
            + self.verts.capacity() * size_of::<cherenkov::kurbo::Point>()
            + self.segs.capacity()
                * size_of::<(cherenkov::kurbo::Vec2, cherenkov::kurbo::Vec2, f64)>()
            + self.edges.capacity() * size_of::<Edge>()
            + self.decoded.capacity() * size_of::<IntegerEdge>()
            + self.ends.capacity() * size_of::<i64>()
            + self.sweep.heap_bytes()) as u64
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// The nearest unit of 1/256 px, ties rounded up: the tile origins are
/// multiples of 127 × 256 units, so the same frame point rounds to the
/// same unit from every tile, and the ±32512-unit range can never reach
/// the `i16` limits.
#[expect(
    clippy::cast_possible_truncation,
    clippy::suboptimal_flops,
    reason = "the float-to-int cast is the quantization rule; inputs stay in \
              ±32512. `v * 256 + 0.5` rounds once — the multiply is a power \
              of two and exact — so it equals `mul_add` without the libcall"
)]
fn quantize(v: f64) -> i16 {
    ifloor(v * UNIT + 0.5) as i16
}

/// `v.floor()` as an integer: truncation plus a one-step correction for
/// negative fractions — `cvttsd2si`, never a libcall.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the correction compares against the truncated value; inputs are \
              tile and quantization magnitudes, far under 2^52"
)]
fn ifloor(v: f64) -> i64 {
    let t = v as i64;
    t - i64::from(v < t as f64)
}

/// The tile of the frame grid containing `(x, y)` — floor to a 127 px
/// boundary, so a point exactly on a boundary belongs to the tile
/// starting there.
fn tile_index(x: f64, y: f64) -> (i64, i64) {
    (ifloor(x / TILE), ifloor(y / TILE))
}

/// Emits `e`'s quantized pieces to `emit` as `(tile index, piece)`
/// triples: the part inside each crossed range boundary becomes its own
/// edge under the tile holding its start.
#[expect(
    clippy::cast_precision_loss,
    reason = "tile indices far under 2^52 become f64 origins exactly"
)]
fn split(e: &Edge, mut emit: impl FnMut(i16, i16, QEdge)) {
    let (mut x0, mut y0) = (f64::from(e.x0), f64::from(e.y0));
    let (x1, y1) = (f64::from(e.x1), f64::from(e.y1));
    loop {
        let (txi, tyi) = tile_index(x0, y0);
        let (tx, ty) = (txi as f64 * TILE, tyi as f64 * TILE);
        // The first range boundary the open end crosses. The far side
        // (+127) is a grid line, so snapping the exit coordinate lands
        // the next piece's start inside the neighbouring tile exactly —
        // interpolation rounding cannot put it back in this one.
        let (rx, ry) = (x0 - tx, y0 - ty);
        let (ex, ey) = (x1 - tx, y1 - ty);
        let (mut t, mut snap_x, mut snap_y) = (f64::INFINITY, None, None);
        if ex > TILE {
            t = (TILE - rx) / (ex - rx);
            snap_x = Some(tx + TILE);
        } else if ex < -TILE {
            t = (-TILE - rx) / (ex - rx);
            snap_x = Some(tx - TILE);
        }
        if ey > TILE {
            let s = (TILE - ry) / (ey - ry);
            if s < t {
                t = s;
                snap_x = None;
                snap_y = Some(ty + TILE);
            }
        } else if ey < -TILE {
            let s = (-TILE - ry) / (ey - ry);
            if s < t {
                t = s;
                snap_x = None;
                snap_y = Some(ty - TILE);
            }
        }
        let inside = t >= 1.0;
        let (px, py) = if inside {
            (x1, y1)
        } else {
            (
                snap_x.unwrap_or_else(|| t.mul_add(x1 - x0, x0)),
                snap_y.unwrap_or_else(|| t.mul_add(y1 - y0, y0)),
            )
        };
        let q = QEdge {
            x0: quantize(x0 - tx),
            y0: quantize(y0 - ty),
            x1: quantize(px - tx),
            y1: quantize(py - ty),
        };
        // Quantization can flatten a piece; horizontal edges carry no
        // area and drop out as in `flatten_edges`.
        if q.y0 != q.y1 {
            match (i16::try_from(txi), i16::try_from(tyi)) {
                (Ok(txi), Ok(tyi)) => emit(txi, tyi, q),
                _ => contract_violation!(
                    "frame-space tile index ({txi}, {tyi}) exceeds ±32767; \
                     the edge piece is dropped"
                ),
            }
        }
        if inside {
            break;
        }
        x0 = px;
        y0 = py;
    }
}

/// Fast single-tile quantization + fallback to multi-tile [`split`].
#[expect(
    clippy::cast_precision_loss,
    reason = "tile indices far under 2^52 become f64 origins exactly"
)]
#[inline]
fn push_quantized(out: &mut Vec<IntegerEdge>, e: &Edge) {
    let (x0, y0) = (f64::from(e.x0), f64::from(e.y0));
    let (x1, y1) = (f64::from(e.x1), f64::from(e.y1));
    let (txi, tyi) = tile_index(x0, y0);
    let (tx, ty) = (txi as f64 * TILE, tyi as f64 * TILE);
    let (ex, ey) = (x1 - tx, y1 - ty);
    if (-TILE..=TILE).contains(&ex) && (-TILE..=TILE).contains(&ey) {
        let qy0 = quantize(y0 - ty);
        let qy1 = quantize(ey);
        if qy0 != qy1 {
            match (i16::try_from(txi), i16::try_from(tyi)) {
                (Ok(txi), Ok(tyi)) => {
                    let ox = i32::from(txi) * TILE_UNITS;
                    let oy = i32::from(tyi) * TILE_UNITS;
                    let qx0 = quantize(x0 - tx);
                    let qx1 = quantize(ex);
                    out.push(IntegerEdge::new(
                        i64::from(ox + i32::from(qx0)) << 8,
                        i64::from(oy + i32::from(qy0)) << 8,
                        i64::from(ox + i32::from(qx1)) << 8,
                        i64::from(oy + i32::from(qy1)) << 8,
                    ));
                }
                _ => contract_violation!(
                    "frame-space tile index ({txi}, {tyi}) exceeds ±32767; \
                     the edge piece is dropped"
                ),
            }
        }
        return;
    }
    split(e, |tx, ty, q| {
        out.push(decode_scalar(
            [i32::from(tx) * TILE_UNITS, i32::from(ty) * TILE_UNITS],
            q.word(),
        ));
    });
}

/// Conservative `[x_min, x_max]` interval of a clipped `IntegerEdge` over
/// `[e.top, e.bottom)`, widened by 4 subpixel units (`~6e-5 px`) to absorb
/// `f64` endpoint rounding without merging genuinely separated stroke edges.
#[expect(
    clippy::cast_precision_loss,
    reason = "edge coordinates fit f64 and widening by 4 subpixels guarantees conservative containment"
)]
#[inline]
fn edge_x_span(e: IntegerEdge) -> (f64, f64) {
    const PAD: f64 = 4.0;
    let dy = (e.y1 - e.y0) as f64;
    let slope = (e.x1 - e.x0) as f64 / dy;
    let xt = ((e.top - e.y0) as f64).mul_add(slope, e.x0 as f64);
    let xb = ((e.bottom - e.y0) as f64).mul_add(slope, e.x0 as f64);
    (xt.min(xb) - PAD, xt.max(xb) + PAD)
}

/// Checks whether a set of edges clipped to `[lo, hi)` has zero net winding
/// across ALL `y ∈ [lo, hi)` (exact conservation of winding — handles dropped
/// horizontal edges rigorously).
fn is_winding_balanced(edges: &[IntegerEdge], scratch: &mut Vec<(i64, i32)>) -> bool {
    scratch.clear();
    for &e in edges {
        let sign = if e.y0 < e.y1 { 1_i32 } else { -1_i32 };
        scratch.push((e.top, sign));
        scratch.push((e.bottom, -sign));
    }
    scratch.sort_unstable_by_key(|&(y, _)| y);
    let mut running = 0_i32;
    let mut i = 0;
    while i < scratch.len() {
        let y = scratch[i].0;
        while i < scratch.len() && scratch[i].0 == y {
            running += scratch[i].1;
            i += 1;
        }
        if running != 0 {
            return false;
        }
    }
    true
}

/// Exact non-crossing check for a 2-edge winding-balanced component (`NonZero`
/// or `EvenOdd`): if both edges share `[top, bottom)`, have opposite signs, and
/// do not cross or coincide in `[top, bottom)`, emit them directly without
/// running `Sweep`.
#[inline]
fn try_emit_pair(a: IntegerEdge, b: IntegerEdge, out: &mut Vec<Boundary>) -> bool {
    if a.top != b.top || a.bottom != b.bottom {
        return false;
    }
    let sa = if a.y0 < a.y1 { 1_i32 } else { -1_i32 };
    let sb = if b.y0 < b.y1 { 1_i32 } else { -1_i32 };
    if sa + sb != 0 {
        return false;
    }
    // Check strict separation at both `top` and `bottom` in exact i128:
    // x_a(y) - x_b(y) has the same non-zero sign at top and bottom => no crossing.
    let (ax, ay, adx, ady) = if a.y0 < a.y1 {
        (a.x0, a.y0, a.x1 - a.x0, a.y1 - a.y0)
    } else {
        (a.x1, a.y1, a.x0 - a.x1, a.y0 - a.y1)
    };
    let (bx, by, bdx, bdy) = if b.y0 < b.y1 {
        (b.x0, b.y0, b.x1 - b.x0, b.y1 - b.y0)
    } else {
        (b.x1, b.y1, b.x0 - b.x1, b.y0 - b.y1)
    };
    let (ad, bd) = (i128::from(ady), i128::from(bdy));
    let (adx, bdx) = (i128::from(adx), i128::from(bdx));
    let diff_at = |y: i64| -> i128 {
        i128::from(ax - bx) * ad * bd + i128::from(y - ay) * adx * bd
            - i128::from(y - by) * bdx * ad
    };
    let d_top = diff_at(a.top);
    let d_bot = diff_at(a.bottom);
    // Strict same sign (or one endpoint touches while the other is strictly separated).
    let separated = (d_top > 0 && d_bot >= 0)
        || (d_top >= 0 && d_bot > 0)
        || (d_top < 0 && d_bot <= 0)
        || (d_top <= 0 && d_bot < 0);
    if !separated {
        return false;
    }
    let a_is_left = d_top < 0 || d_bot < 0;
    // Leftmost boundary transitions 0 -> ±1 (sign +1), rightmost transitions ±1 -> 0 (sign -1).
    let (left, right) = if a_is_left { (a, b) } else { (b, a) };
    let emit_dir = |mut e: IntegerEdge, positive: bool, out: &mut Vec<Boundary>| {
        if (e.y0 < e.y1) != positive {
            std::mem::swap(&mut e.x0, &mut e.x1);
            std::mem::swap(&mut e.y0, &mut e.y1);
        }
        out.push(Boundary::new(e));
    };
    emit_dir(left, true, out);
    emit_dir(right, false, out);
    true
}

/// How `EdgeTiles::compile_scratch_edges` resolves winding for `scratch.edges`.
#[derive(Clone, Copy, Debug)]
pub enum CompileMode {
    /// Edges are already provably disjoint; skip both disjointness proof and sweep.
    Disjoint,
    /// Run the fast disjointness proof on small edge sets before sweeping.
    Check(cherenkov::FillRule),
    /// Known to self-overlap; skip the disjointness proof and sweep directly.
    Sweep(cherenkov::FillRule),
}

#[derive(Default)]
struct StripScratch {
    sweep: super::topology::Sweep,
    keyed: Vec<(f32, f32, u32)>,
    group: Vec<IntegerEdge>,
    bal: Vec<(i64, i32)>,
}

/// Compiles one horizontal strip using exact winding-balanced X-component
/// decomposition: disjoint X-intervals with zero net winding across the strip
/// run independently with tiny active sets, and non-crossing 2-edge strips
/// bypass `Sweep` completely.
#[expect(
    clippy::cast_possible_truncation,
    reason = "strip edge counts fit u32; f32 bounds carry conservative padding"
)]
fn compile_strip_decomposed(
    strip: &[IntegerEdge],
    rule: cherenkov::FillRule,
    sc: &mut StripScratch,
    out: &mut Vec<Boundary>,
) {
    if strip.len() < 16 {
        sc.sweep.compile(strip, rule);
        for visible in &sc.sweep.output {
            let mut e = strip[visible.source];
            if (e.y0 < e.y1) != (visible.sign > 0) {
                std::mem::swap(&mut e.x0, &mut e.x1);
                std::mem::swap(&mut e.y0, &mut e.y1);
            }
            e.top = visible.top;
            e.bottom = visible.bottom;
            out.push(Boundary::new(e));
        }
        return;
    }
    sc.keyed.clear();
    sc.keyed.reserve(strip.len());
    for (i, &e) in strip.iter().enumerate() {
        let (xmin, xmax) = edge_x_span(e);
        // Conservative f32 ULP padding (~1/4096 px) guarantees overlapping f64
        // spans stay grouped while keeping the sort key at 12 bytes.
        let lo = (xmin - 16.0) as f32;
        let hi = (xmax + 16.0) as f32;
        sc.keyed.push((lo, hi, i as u32));
    }
    sc.keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut idx = 0;
    while idx < sc.keyed.len() {
        sc.group.clear();
        loop {
            let mut cur_max = sc.keyed[idx].1;
            sc.group.push(strip[sc.keyed[idx].2 as usize]);
            idx += 1;
            while idx < sc.keyed.len() && sc.keyed[idx].0 <= cur_max {
                cur_max = cur_max.max(sc.keyed[idx].1);
                sc.group.push(strip[sc.keyed[idx].2 as usize]);
                idx += 1;
            }
            if idx == sc.keyed.len() || is_winding_balanced(&sc.group, &mut sc.bal) {
                break;
            }
        }
        if sc.group.len() == 2 && try_emit_pair(sc.group[0], sc.group[1], out) {
            continue;
        }
        sc.sweep.compile(&sc.group, rule);
        for visible in &sc.sweep.output {
            let mut e = sc.group[visible.source];
            if (e.y0 < e.y1) != (visible.sign > 0) {
                std::mem::swap(&mut e.x0, &mut e.x1);
                std::mem::swap(&mut e.y0, &mut e.y1);
            }
            e.top = visible.top;
            e.bottom = visible.bottom;
            out.push(Boundary::new(e));
        }
    }
}

impl EdgeTiles {
    #[cfg(test)]
    pub fn compile(scratch: &mut EdgeScratch, edges: &[Edge], rule: cherenkov::FillRule) -> Self {
        scratch.edges.clear();
        scratch.edges.extend_from_slice(edges);
        Self::compile_scratch_edges(scratch, CompileMode::Check(rule), None)
    }

    /// Compiles `scratch.edges` directly without copying into a separate slice.
    pub fn compile_scratch_edges(
        scratch: &mut EdgeScratch,
        mode: CompileMode,
        pool: Option<&rayon::ThreadPool>,
    ) -> Self {
        // Only run the full disjointness proof on small edge sets; large
        // non-convex paths / stroked polylines almost always self-overlap at
        // joins, where the proof pays a full sweep only to return false.
        let rule = match mode {
            CompileMode::Disjoint => None,
            CompileMode::Sweep(r) => Some(r),
            CompileMode::Check(r) => {
                let disjoint = scratch.edges.len() < 128
                    && cherenkov::lowering::proves_disjoint(&scratch.edges);
                (!disjoint).then_some(r)
            }
        };
        scratch.decoded.clear();
        for e in &scratch.edges {
            push_quantized(&mut scratch.decoded, e);
        }
        Self::build_decoded(scratch, rule, pool)
    }

    #[cfg(test)]
    pub fn new(scratch: &mut EdgeScratch, edges: impl Iterator<Item = Edge>) -> Self {
        scratch.decoded.clear();
        for e in edges {
            push_quantized(&mut scratch.decoded, &e);
        }
        Self::build_decoded(scratch, None, None)
    }

    fn build_decoded(
        scratch: &mut EdgeScratch,
        rule: Option<cherenkov::FillRule>,
        pool: Option<&rayon::ThreadPool>,
    ) -> Self {
        let mut bounds = [i64::MAX, i64::MAX, i64::MIN, i64::MIN];
        for e in &scratch.decoded {
            bounds[0] = bounds[0].min(e.x0.min(e.x1));
            bounds[1] = bounds[1].min(e.y0.min(e.y1));
            bounds[2] = bounds[2].max(e.x0.max(e.x1));
            bounds[3] = bounds[3].max(e.y0.max(e.y1));
        }
        if let Some(rule) = rule {
            if let Some(pool) = pool.filter(|p| p.current_num_threads() > 1)
                && scratch.decoded.len() >= 256
                && let Some(built) = Self::build_parallel_strips(
                    &scratch.decoded,
                    rule,
                    bounds,
                    &mut scratch.ends,
                    pool,
                )
            {
                return built;
            }
            if (256..4096).contains(&scratch.decoded.len()) {
                let mut out = Vec::with_capacity(scratch.decoded.len());
                let mut sc = StripScratch {
                    sweep: std::mem::take(&mut scratch.sweep),
                    ..StripScratch::default()
                };
                compile_strip_decomposed(&scratch.decoded, rule, &mut sc, &mut out);
                scratch.sweep = sc.sweep;
                let total = out.len();
                return Self::finish_exact(
                    total,
                    out.into_iter(),
                    &mut scratch.ends,
                    bounds,
                    false,
                );
            }
            scratch.sweep.compile(&scratch.decoded, rule);
            let total = scratch.sweep.output.len();
            Self::finish_exact(
                total,
                scratch.sweep.output.iter().map(|visible| {
                    let mut e = scratch.decoded[visible.source];
                    if (e.y0 < e.y1) != (visible.sign > 0) {
                        std::mem::swap(&mut e.x0, &mut e.x1);
                        std::mem::swap(&mut e.y0, &mut e.y1);
                    }
                    e.top = visible.top;
                    e.bottom = visible.bottom;
                    Boundary::new(e)
                }),
                &mut scratch.ends,
                bounds,
                false,
            )
        } else {
            let total = scratch.decoded.len();
            Self::finish_exact(
                total,
                scratch.decoded.iter().copied().map(Boundary::new),
                &mut scratch.ends,
                bounds,
                false,
            )
        }
    }

    /// Exact parallel Y-strip winding compilation: partitions the vertical span
    /// along whole-pixel row cuts so each horizontal strip has zero incoming
    /// winding at `-∞` and runs independently on `pool`. Clipped edges keep
    /// their exact supporting `IntegerEdge` lines.
    fn build_parallel_strips(
        decoded: &[IntegerEdge],
        rule: cherenkov::FillRule,
        bounds: [i64; 4],
        ends: &mut Vec<i64>,
        pool: &rayon::ThreadPool,
    ) -> Option<Self> {
        let threads = pool.current_num_threads();
        let target_strips = threads
            .max(decoded.len() / 512)
            .min(decoded.len() / 256)
            .clamp(2, 64);
        let step = (decoded.len() / 256).max(1);
        let mut samples: Vec<i64> = decoded.iter().step_by(step).map(|e| e.top).collect();
        samples.sort_unstable();
        let y_min = bounds[1];
        let y_max = bounds[3];
        let mut cuts: Vec<i64> = Vec::with_capacity(target_strips + 1);
        cuts.push(y_min);
        for s in 1..target_strips {
            let raw = samples[s * samples.len() / target_strips];
            let cut = (raw >> 16) << 16;
            if cut > *cuts.last().unwrap() && cut < y_max {
                cuts.push(cut);
            }
        }
        cuts.push(y_max);
        let num_strips = cuts.len() - 1;
        if num_strips < 2 {
            return None;
        }
        let est = (decoded.len() / num_strips).saturating_add(64);
        let mut strips: Vec<Vec<IntegerEdge>> =
            (0..num_strips).map(|_| Vec::with_capacity(est)).collect();
        let mut prev_s = 0usize;
        for &e in decoded {
            let first = if e.top >= cuts[prev_s] && e.top < cuts[prev_s + 1] {
                prev_s
            } else {
                let f = cuts
                    .partition_point(|&c| c <= e.top)
                    .saturating_sub(1)
                    .min(num_strips - 1);
                prev_s = f;
                f
            };
            for s in first..num_strips {
                let lo = cuts[s];
                if lo >= e.bottom {
                    break;
                }
                let hi = cuts[s + 1];
                let mut clipped = e;
                clipped.top = e.top.max(lo);
                clipped.bottom = e.bottom.min(hi);
                if clipped.top < clipped.bottom {
                    strips[s].push(clipped);
                }
            }
        }
        let mut parts: Vec<Vec<Boundary>> = (0..num_strips).map(|_| Vec::new()).collect();
        let compile_one = |strip: &[IntegerEdge], out: &mut Vec<Boundary>| {
            if strip.is_empty() {
                return;
            }
            let mut sc = StripScratch::default();
            out.reserve(strip.len());
            compile_strip_decomposed(strip, rule, &mut sc, out);
            out.sort_unstable_by_key(|b| b.top());
        };
        pool.in_place_scope(|scope| {
            let mut part_iter = parts.iter_mut();
            let mut strip_iter = strips.iter();
            let first_part = part_iter.next();
            let first_strip = strip_iter.next();
            for (part, strip) in part_iter.zip(strip_iter) {
                scope.spawn(move |_| compile_one(strip, part));
            }
            if let (Some(part), Some(strip)) = (first_part, first_strip) {
                compile_one(strip, part);
            }
        });
        let total: usize = parts.iter().map(Vec::len).sum();
        Some(Self::finish_exact(
            total,
            parts.into_iter().flat_map(Vec::into_iter),
            ends,
            bounds,
            true,
        ))
    }

    fn finish_exact(
        count: usize,
        mut prepared: impl Iterator<Item = Boundary>,
        ends: &mut Vec<i64>,
        bounds: [i64; 4],
        presorted: bool,
    ) -> Self {
        let nodes = intervals::leaves(count) * 2;
        let mut words = Arc::<[Word]>::new_uninit_slice(HEAD + count * 4 + nodes);
        let out = Arc::get_mut(&mut words).expect("fresh allocation");
        let (head, data) = out.split_at_mut(HEAD);
        let (payload, tree) = data.split_at_mut(count * 4);
        head[0].write(u64::try_from(count).expect("boundary count fits u64"));
        for (slot, value) in head[2..].iter_mut().zip(bounds) {
            slot.write(value.cast_unsigned());
        }
        for slot in payload.as_chunks_mut::<4>().0 {
            let boundary = prepared.next().expect("exact boundary count");
            for (word, value) in slot.iter_mut().zip(boundary.words()) {
                word.write(value);
            }
        }
        // SAFETY: Every `Boundary` slot in `payload` was initialized above,
        // `Boundary` is `#[repr(transparent)]` over `[Word; 4]`, and `tree`
        // points to `nodes` properly aligned `Word`s initialized by
        // `intervals::tree`.
        unsafe {
            let prepared =
                std::slice::from_raw_parts_mut(payload.as_mut_ptr().cast::<Boundary>(), count);
            if presorted {
                debug_assert!(
                    prepared.windows(2).all(|w| w[0].top() <= w[1].top()),
                    "presorted boundaries must be ordered by top"
                );
            } else {
                prepared.sort_unstable_by_key(|b| b.top());
            }
            let (band, window) = intervals::vertical_capacity(prepared, ends);
            head[1].write(
                u64::from(u32::try_from(band).expect("band count fits u32"))
                    | u64::from(u32::try_from(window).expect("interval count fits u32")) << 32,
            );
            let tree = std::slice::from_raw_parts_mut(tree.as_mut_ptr().cast::<Word>(), nodes);
            intervals::tree(tree, prepared);
        }
        Self {
            // SAFETY: `head`, `tree`, and `payload` partition `words` and all
            // three slices were fully initialized above.
            words: unsafe { words.assume_init() },
        }
    }

    /// Transient masks already carry exact placement-grid edges.
    pub fn from_boundaries(edges: &[IntegerEdge]) -> Self {
        let prepared = edges
            .iter()
            .copied()
            .filter(|e| e.top < e.bottom)
            .map(Boundary::new);
        // Supporting endpoints conservatively bound every visible interval.
        // Transient intersections are draws as well as masks, so their
        // retained bounds must remain valid for culling and band selection.
        let bounds = edges.iter().filter(|e| e.top < e.bottom).fold(
            [i64::MAX, i64::MAX, i64::MIN, i64::MIN],
            |[x0, y0, x1, y1], e| {
                [
                    x0.min(e.x0.min(e.x1)),
                    y0.min(e.top),
                    x1.max(e.x0.max(e.x1)),
                    y1.max(e.bottom),
                ]
            },
        );
        Self::finish(prepared, &mut Vec::new(), bounds)
    }

    fn finish(
        mut prepared: impl Iterator<Item = Boundary> + Clone,
        ends: &mut Vec<i64>,
        bounds: [i64; 4],
    ) -> Self {
        let count = prepared.clone().count();
        let nodes = intervals::leaves(count) * 2;
        let mut words = Arc::<[Word]>::new_uninit_slice(HEAD + count * 4 + nodes);
        let out = Arc::get_mut(&mut words).expect("fresh allocation");
        let (head, data) = out.split_at_mut(HEAD);
        let (payload, tree) = data.split_at_mut(count * 4);
        head[0].write(u64::try_from(count).expect("boundary count fits u64"));
        for (slot, value) in head[2..].iter_mut().zip(bounds) {
            slot.write(value.cast_unsigned());
        }
        // Initialize through checked word slices before viewing the payload as
        // boundaries; iterator length is not relied on for memory safety.
        for slot in payload.as_chunks_mut::<4>().0 {
            let boundary = prepared.next().expect("exact boundary count");
            for (word, value) in slot.iter_mut().zip(boundary.words()) {
                word.write(value);
            }
        }
        // SAFETY: Boundary is repr(C), consists of four eight-byte fields,
        // and has the same alignment as Word. The loop above initializes the
        // entire payload. The tree and payload are disjoint.
        unsafe {
            let prepared =
                std::slice::from_raw_parts_mut(payload.as_mut_ptr().cast::<Boundary>(), count);
            prepared.sort_unstable_by_key(|b| b.top());
            let (band, window) = intervals::vertical_capacity(prepared, ends);
            head[1].write(
                u64::from(u32::try_from(band).expect("band count fits u32"))
                    | u64::from(u32::try_from(window).expect("interval count fits u32")) << 32,
            );
            let tree = std::slice::from_raw_parts_mut(tree.as_mut_ptr().cast::<Word>(), nodes);
            intervals::tree(tree, prepared);
        }
        Self {
            // SAFETY: header, boundary payload and every tree node are initialized.
            words: unsafe { words.assume_init() },
        }
    }

    pub fn boundaries(&self) -> &[Boundary] {
        // SAFETY: finish initializes this aligned Boundary payload in place;
        // it remains immutable for the lifetime of the Arc.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().add(HEAD).cast(), self.len()) }
    }

    #[inline]
    pub fn visit(&self, top: i64, bottom: i64, emit: impl FnMut(Boundary)) {
        if self.bounds()[3] <= top {
            return;
        }
        intervals::visit(
            self.boundaries(),
            &self.words[HEAD + self.len() * 4..],
            top,
            bottom,
            emit,
        );
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "two u32 counts packed in one word"
    )]
    pub fn vertical_capacity(&self, windowed: bool) -> usize {
        if windowed {
            (self.words[1] >> 32) as usize
        } else {
            self.words[1] as u32 as usize
        }
    }

    pub fn bounds(&self) -> [i64; 4] {
        self.words[2..HEAD]
            .try_into()
            .map(|v: [u64; 4]| v.map(u64::cast_signed))
            .unwrap()
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "count was written from usize on this machine"
    )]
    pub fn len(&self) -> usize {
        self.words[0] as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[cfg(test)]
    pub(super) fn identity(&self) -> usize {
        Arc::as_ptr(&self.words).cast::<u64>() as usize
    }

    pub(super) fn strong_count(&self) -> usize {
        Arc::strong_count(&self.words)
    }
    pub fn heap_bytes(&self) -> u64 {
        (self.words.len() * size_of::<Word>() + 2 * size_of::<usize>()) as u64
    }

    #[cfg(test)]
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "test conversion to pixels"
    )]
    pub fn iter(&self) -> impl Iterator<Item = Edge> + '_ {
        self.boundaries().iter().map(|b| {
            let (x0, y0, x1, y1) = (
                b.x / 65536.0,
                b.top() as f64 / 65536.0,
                ((b.bottom - b.top()) as f64).mul_add(b.slope, b.x) / 65536.0,
                b.bottom as f64 / 65536.0,
            );
            if b.sign() > 0 {
                Edge {
                    x0: x0 as f32,
                    y0: y0 as f32,
                    x1: x1 as f32,
                    y1: y1 as f32,
                }
            } else {
                Edge {
                    x0: x1 as f32,
                    y0: y1 as f32,
                    x1: x0 as f32,
                    y1: y0 as f32,
                }
            }
        })
    }
}

impl std::fmt::Debug for EdgeTiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeTiles")
            .field("boundaries", &self.len())
            .field("bounds", &self.bounds())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_boundary_geometry_retains_device_bounds() {
        let raw = [
            IntegerEdge::new(5 * ONE, 0, 5 * ONE, 10 * ONE),
            IntegerEdge::new(10 * ONE, 10 * ONE, 10 * ONE, 0),
        ];
        let edges = EdgeTiles::from_boundaries(&raw);
        assert_eq!(edges.bounds(), [5 * ONE, 0, 10 * ONE, 10 * ONE]);
        assert!(!edges.is_empty());
    }

    #[test]
    fn interval_queries_match_exact_translated_ranges() {
        let raw: Vec<_> = (0..257_i64)
            .map(|i| {
                let top = (i * 977) % (80 * ONE) - 32 * ONE;
                let bottom = top + 1 + (i * 7919) % (48 * ONE);
                IntegerEdge::new(i * ONE, top, i * ONE, bottom)
            })
            .collect();
        let edges = EdgeTiles::from_boundaries(&raw);
        for offset in [-33 * ONE, -1, 0, 1, 17 * ONE + 19] {
            for height in [1, 3, 16, 37] {
                for row in -40..96 {
                    let top = row * ONE - offset;
                    let bottom = top + height * ONE;
                    let expected: Vec<_> = edges
                        .boundaries()
                        .iter()
                        .filter(|b| b.top() < bottom && b.bottom > top)
                        .map(|b| b.x.to_bits())
                        .collect();
                    let mut actual = Vec::new();
                    edges.visit(top, bottom, |b| actual.push(b.x.to_bits()));
                    assert_eq!(actual, expected);
                    assert!(actual.len() <= edges.vertical_capacity(height > 16));
                }
            }
        }
        let empty = EdgeTiles::from_boundaries(&[]);
        empty.visit(-ONE, ONE, |_| panic!("empty geometry has no intervals"));
    }

    fn edge(x0: f32, y0: f32, x1: f32, y1: f32) -> Edge {
        Edge { x0, y0, x1, y1 }
    }

    fn tiled(input: &[Edge]) -> EdgeTiles {
        EdgeTiles::new(&mut EdgeScratch::default(), input.iter().copied())
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "placement 1000000000000 px does not fit i32 pixels")
    )]
    fn a_placement_beyond_i32_pixels_is_clamped() {
        let at = Fixed::new([1.0e12, -1.0e12]);
        assert_eq!(at.whole, [i32::MAX, i32::MIN]);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "tile index (3937007, 0) exceeds ±32767")
    )]
    fn an_edge_beyond_the_tile_index_range_is_dropped() {
        let far = 5.0e8;
        let tiles = tiled(&[edge(far, 0.0, far, 10.0)]);
        assert!(tiles.is_empty());
    }

    #[test]
    fn compiled_intervals_keep_the_original_line_at_crossings() {
        let input = [
            edge(0.25, 0.125, 6.75, 7.875),
            edge(6.75, 7.875, 0.5, 7.0),
            edge(0.5, 7.0, 7.0, 0.25),
            edge(7.0, 0.25, 0.25, 0.125),
        ];
        let tiles = EdgeTiles::compile(
            &mut EdgeScratch::default(),
            &input,
            cherenkov::FillRule::NonZero,
        );
        let expected =
            crate::render::raster::coverage_mask(&input, cherenkov::FillRule::NonZero, 8, 8);
        for band in [3, 8] {
            let mut actual = vec![0.0f32; 64];
            let mut compiler = crate::render::coverage::Compiler::default();
            for top in (0..8).step_by(band) {
                let end = (top + band).min(8);
                compiler.prepare(&tiles, Fixed::default(), top..end, 8);
                compiler.rows(end - top, |y, range, run| {
                    for (i, x) in range.enumerate() {
                        actual[(top + y) * 8 + x] = run.at(i);
                    }
                });
            }
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| (a - b).abs() <= 1e-6)
            );
        }
    }

    /// The largest coordinate difference between two edges.
    fn distance(a: &Edge, b: &Edge) -> f32 {
        (a.x0 - b.x0)
            .abs()
            .max((a.y0 - b.y0).abs())
            .max((a.x1 - b.x1).abs())
            .max((a.y1 - b.y1).abs())
    }

    /// Every decoded edge matches its input within half a unit —
    /// 1/512 px.
    #[test]
    fn round_trip_within_half_a_unit() {
        let input = [
            edge(1.0, 2.0, 37.31, 90.7),
            edge(200.0, 10.0, 5.5, 64.25),
            edge(64.0, 200.0, 64.25, 5.0),
            edge(0.125, 300.0, 99.75, 129.5),
        ];
        let tiles = tiled(&input);
        assert_eq!(tiles.len(), input.len());
        for q in tiles.iter() {
            let nearest = input
                .iter()
                .map(|e| distance(e, &q))
                .fold(f32::INFINITY, f32::min);
            assert!(nearest <= 1.0 / 512.0, "decoded {q:?} drifted {nearest}");
        }
    }

    /// An edge whose other endpoint leaves the tile's ±127 px range is
    /// split at the range boundary — a tile grid line — into one piece
    /// per tile the remainder enters.
    #[test]
    fn edge_longer_than_the_tile_range_splits() {
        let tiles = tiled(&[edge(10.0, 10.0, 500.0, 380.0)]);
        assert!(tiles.len() > 2, "expected several pieces: {tiles:?}");
        // The pieces tile the original segment: along its (monotone)
        // direction each piece ends where the next starts, within the
        // quantization step.
        let mut decoded: Vec<Edge> = tiles.iter().collect();
        decoded.sort_by(|a, b| a.x0.partial_cmp(&b.x0).unwrap());
        for pair in decoded.windows(2) {
            assert!((pair[0].x1 - pair[1].x0).abs() <= 1.0 / 127.0);
            assert!((pair[0].y1 - pair[1].y0).abs() <= 1.0 / 127.0);
        }
        assert!((decoded[0].x0 - 10.0).abs() <= 1.0 / 512.0);
        assert!((decoded.last().unwrap().x1 - 500.0).abs() <= 1.0 / 512.0);
    }

    /// An edge starting exactly on a tile boundary belongs to the tile
    /// starting there.
    #[test]
    fn start_on_a_tile_boundary() {
        let tiles = tiled(&[edge(127.0, 5.0, 140.0, 60.0)]);
        let e = tiles.iter().next().unwrap();
        assert_eq!(e.x0, 127.0);
        assert!((e.y0 - 5.0).abs() <= 1.0 / 512.0);
        // A corner start belongs to the tile at the corner.
        let tiles = tiled(&[edge(127.0, 127.0, 140.0, 150.0)]);
        let e = tiles.iter().next().unwrap();
        assert_eq!([e.x0, e.y0], [127.0, 127.0]);
    }

    /// Negative frame coordinates tile and decode like positive ones:
    /// floor to the 127 px grid, not truncation toward zero.
    #[test]
    fn negative_frame_coordinates() {
        let input = [
            edge(-50.0, -50.0, -20.0, -60.0),
            edge(-20.0, -10.0, -5.0, -60.0),
        ];
        let tiles = tiled(&input);
        // Both edges start in the (-127, -127) tile and stay in range.
        assert_eq!(tiles.len(), 2);
        for q in tiles.iter() {
            assert!(
                input.iter().any(|e| distance(e, &q) <= 1.0 / 512.0),
                "decoded {q:?}"
            );
        }
    }

    /// A placement offset moves the decoded edges, not the retained
    /// geometry: the same allocation serves every translation.
    #[test]
    fn translation_reuses_the_same_geometry() {
        let geometry = tiled(&[edge(1.0, 2.0, 40.0, 60.0), edge(40.0, 60.0, 90.0, 12.5)]);
        let moved = geometry.clone();
        assert_eq!(geometry.identity(), moved.identity());
        let at = |offset: [f32; 2]| -> Vec<(f32, f32, f32, f32)> {
            moved
                .iter()
                .map(|e| {
                    (
                        e.x0 + offset[0],
                        e.y0 + offset[1],
                        e.x1 + offset[0],
                        e.y1 + offset[1],
                    )
                })
                .collect()
        };
        let (a, b) = (at([10.0, 20.0]), at([13.25, -40.5]));
        for (a, b) in a.iter().zip(&b) {
            assert!((a.0 + 3.25 - b.0).abs() <= 1.0 / 256.0);
            assert!((a.1 - 60.5 - b.1).abs() <= 1.0 / 256.0);
        }
    }

    /// The stored bounds are the decoded edges' extrema — what the
    /// placement's `bbox_of` reduced per edge.
    #[test]
    fn bounds_match_the_decoded_extrema() {
        let tiles = tiled(&[
            edge(1.0, 2.0, 37.31, 90.7),
            edge(200.0, 10.0, 5.5, 64.25),
            edge(-64.0, 200.0, -64.25, 5.0),
        ]);
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for e in tiles.iter() {
            x0 = x0.min(e.x0.min(e.x1));
            y0 = y0.min(e.y0.min(e.y1));
            x1 = x1.max(e.x0.max(e.x1));
            y1 = y1.max(e.y0.max(e.y1));
        }
        assert_eq!(
            tiles.bounds(),
            [x0, y0, x1, y1].map(|v| IntegerEdge::from(edge(v, v, v, v)).x0)
        );
    }

    /// Many disjoint closed rectangles whose sides each cross two tile
    /// rows downward and back up, on fractional coordinates including
    /// exact half units: the decoded form must keep coverage within
    /// 1/128 per pixel — the encode loses no winding along any row.
    #[expect(
        clippy::cast_precision_loss,
        reason = "sub-pixel test offsets; the range is tiny"
    )]
    #[test]
    fn rectangles_keep_coverage_across_tile_rows() {
        let mut edges = Vec::new();
        for i in 0..120 {
            // 3 px wide, y 50..300, fractional offsets with exact half
            // units.
            let x = (i as f32).mul_add(5.0, 2.0) + (i % 7) as f32 / 512.0;
            let y0 = 50.0 + (i % 5) as f32 / 512.0;
            let y1 = 300.0 + (i % 3) as f32 / 512.0;
            edges.push(edge(x, y0, x + 3.0, y0));
            edges.push(edge(x + 3.0, y0, x + 3.0, y1));
            edges.push(edge(x + 3.0, y1, x, y1));
            edges.push(edge(x, y1, x, y0));
        }
        let tiles = tiled(&edges);
        let decoded: Vec<Edge> = tiles.iter().collect();
        let (w, h) = (640usize, 360usize);
        let a = crate::render::raster::coverage_mask(&edges, cherenkov::FillRule::NonZero, w, h);
        let b = crate::render::raster::coverage_mask(&decoded, cherenkov::FillRule::NonZero, w, h);
        let worst = a
            .iter()
            .zip(&b)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst <= 1.0 / 128.0, "worst coverage delta {worst}");
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "small synthetic test coordinates fit f32"
    )]
    #[test]
    fn parallel_strips_compile_matches_single_threaded_and_keeps_top_order() {
        // Build >= 256 edges spanning multiple Y-strips with tall vertical
        // sides (slope == 0.0), overlapping/crossing bars, and coincident
        // collinear edges so parallel strips route clipped edges through
        // `topology::Sweep` and exercise `intervals::vertical_capacity`.
        let mut edges = Vec::new();
        let push_rect = |edges: &mut Vec<Edge>, x0: f32, y0: f32, x1: f32, y1: f32| {
            edges.push(edge(x0, y0, x1, y0));
            edges.push(edge(x1, y0, x1, y1));
            edges.push(edge(x1, y1, x0, y1));
            edges.push(edge(x0, y1, x0, y0));
        };
        // Short bars scattered vertically across [0, 200] so `cuts` splits into
        // multiple strips and early bottoms sit well ahead of later tops.
        for i in 0..80 {
            let x = ((i % 16) as f32).mul_add(8.0, 2.0);
            let y = (i as f32).mul_add(2.25, 1.0);
            push_rect(&mut edges, x, y, x + 5.0, y + 6.0);
        }
        // Tall overlapping vertical bars crossing all strip boundaries,
        // including coincident collinear sides and diagonals that force
        // groups through `Sweep::compile` instead of `try_emit_pair`.
        for i in 0..16 {
            let x = (i as f32).mul_add(8.0, 3.0);
            push_rect(&mut edges, x, 0.5, x + 6.0, 198.5);
            push_rect(&mut edges, x, 40.0, x + 6.0, 150.0);
            edges.push(edge(x, 0.5, x + 6.0, 198.5));
            edges.push(edge(x + 6.0, 198.5, x + 6.0, 0.5));
            edges.push(edge(x + 6.0, 0.5, x, 198.5));
            edges.push(edge(x, 198.5, x, 0.5));
        }

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("build test thread pool");
        let (w, h) = (140usize, 204usize);

        for rule in [cherenkov::FillRule::NonZero, cherenkov::FillRule::EvenOdd] {
            let mut single_scratch = EdgeScratch::default();
            single_scratch.edges.extend_from_slice(&edges);
            let single = EdgeTiles::compile_scratch_edges(
                &mut single_scratch,
                CompileMode::Sweep(rule),
                None,
            );

            let mut parallel_scratch = EdgeScratch::default();
            parallel_scratch.edges.extend_from_slice(&edges);
            let parallel = EdgeTiles::compile_scratch_edges(
                &mut parallel_scratch,
                CompileMode::Sweep(rule),
                Some(&pool),
            );

            assert!(
                parallel
                    .boundaries()
                    .windows(2)
                    .all(|w| w[0].top() <= w[1].top()),
                "parallel strip boundaries must be sorted by top for {rule:?}"
            );

            let rasterize = |tiles: &EdgeTiles| {
                let mut out = vec![0.0f32; w * h];
                let mut compiler = crate::render::coverage::Compiler::default();
                for top in (0..h).step_by(16) {
                    let end = (top + 16).min(h);
                    compiler.prepare(tiles, Fixed::default(), top..end, w);
                    compiler.rows(end - top, |y, range, run| {
                        for (i, x) in range.enumerate() {
                            out[(top + y) * w + x] = run.at(i);
                        }
                    });
                }
                out
            };

            let expected = rasterize(&single);
            let actual = rasterize(&parallel);
            let worst = expected
                .iter()
                .zip(&actual)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                worst <= 1e-6,
                "parallel strips coverage diverged for {rule:?}: worst delta {worst}"
            );
        }
    }
}
