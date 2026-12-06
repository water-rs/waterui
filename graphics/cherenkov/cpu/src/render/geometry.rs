//! Retained fill and stroke geometry in a draw's
//! translation-normalized [`Frame`], and the per-frame table that carries it
//! from a realization about to be dropped to the lowering that replaces it.
//!
//! Flattening and topology depend on the shape, fill rule, stroke and linear
//! transform in its normalized frame. Integer-grid translations reuse the
//! compiled visible boundaries; raster bands only integrate their area.
//!
//! A static scene records its content again every frame, which drops every
//! realization. Before that happens, the retained edges of the realization
//! are offered here under their key, and the lowering that follows takes
//! them for a draw whose key matches bit for bit instead of flattening,
//! testing and quantizing again.
//!
//! Every cacheable draw is offered, disjoint or not: retained geometry is
//! quantized at build time, so a hit also saves the tile build, and a
//! lookup was already paid whenever the table held any entry.
//!
//! The table lives for one frame: it is allocated at the frame's first
//! cacheable offer and [`GeometryCache::finish_frame`] drops it after the
//! frame's lowering, so it holds no memory between frames and its bound is
//! the draws replaced in one frame. Under critical memory pressure
//! [`GeometryCache::clear`] drops it at once.

use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use arrayvec::ArrayVec;
use cherenkov::ShapeData;
use cherenkov::kurbo::{self, Affine, BezPath, PathEl, Point, Vec2};
use rustc_hash::{FxHashMap, FxHasher};

use super::tiles::{CompileMode, EdgeScratch, EdgeTiles, Fixed};

/// Retained compiled geometry stored in [`GeometryCache`].
enum CachedGeom {
    Edges(EdgeTiles),
    LongPolyline(Arc<super::lower::LongPolyline>),
}

/// One offered draw captured cheaply before hashing: hashed into `BuiltIndex`
/// lazily only if the next frame's lowering matches its linear transform.
struct Staged {
    shape: ShapeData,
    stroke: Option<kurbo::Stroke>,
    linear: [u64; 4],
    geom: CachedGeom,
}

/// One indexed draw: its key's span in the frame's word arena, its path
/// elements when it is one, and its compiled boundaries. About 48 bytes, so an insert or a
/// rehash move is a constant-size copy that never calls memcpy.
struct Entry {
    /// `(start, len)` of the key's words in `BuiltIndex::words`.
    key: (u32, u32),
    /// The shape's path elements; a path compares by element, so its
    /// contents stay out of the arena.
    path: Option<Arc<[PathEl]>>,
    geom: CachedGeom,
}

/// Lazily constructed hash index over [`GeometryCache::staged`].
struct BuiltIndex {
    index: FxHashMap<u64, u32>,
    entries: Vec<Entry>,
    /// The frame's key-word arena; every entry's `key` spans into it.
    words: Vec<u64>,
}

/// Retained draw geometry offered for the current frame, by content hash. A
/// lookup compares the whole key; a different key with the same hash
/// replaces the entry. Offers are staged without hashing and indexed lazily on
/// the first lookup whose linear transform matches, so zoomed/rotated/drifted
/// frames pay zero path-hashing or hash-map allocation overhead.
#[derive(Default)]
pub struct GeometryCache {
    staged: Vec<Staged>,
    built: OnceLock<BuiltIndex>,
    /// Single offered linear transform when all entries share one (`None` if
    /// empty; `mixed = true` if entries have distinct linear parts). Lets
    /// zoomed/drifted frames reject misses in O(1) without hashing paths.
    single_linear: Option<[u64; 4]>,
    mixed_linear: bool,
}

/// The offers of one content about to be dropped. The staging buffer is
/// reserved for its `n` ops at its first cacheable offer, so a content that
/// offers nothing (glyph runs, images, uncacheable shapes) allocates nothing.
pub struct Offers<'a> {
    cache: &'a mut GeometryCache,
    /// Ops still to reserve for; zero once reserved.
    reserve: usize,
}

/// Visible boundaries compiled in the draw's [`Frame`].
pub struct Resolved {
    pub edges: EdgeTiles,
}

impl GeometryCache {
    /// The edges of `shape` under `transform` in its [`Frame`] — its outline
    /// stroked by `stroke` when set. An offered entry with the same key is
    /// reused; otherwise `flatten` produces the flattened frame edges and
    /// their rule, topology is compiled and the retained form is built
    /// in `scratch`. `None` means the shape has no area.
    #[inline]
    fn may_contain_linear(&self, transform: Affine) -> bool {
        if self.staged.is_empty() {
            return false;
        }
        self.mixed_linear || self.single_linear == Some(linear_bits(transform))
    }

    fn built_index(&self) -> &BuiltIndex {
        self.built.get_or_init(|| {
            let n = self.staged.len();
            let mut index = FxHashMap::with_capacity_and_hasher(n, rustc_hash::FxBuildHasher);
            let mut entries = Vec::with_capacity(n);
            let mut words = Vec::with_capacity(n.saturating_mul(16));
            for item in &self.staged {
                let key = Key {
                    shape: &item.shape,
                    stroke: item.stroke.as_ref(),
                    linear: item.linear,
                };
                let start = u32::try_from(words.len()).expect("key words fit u32");
                words.extend(key.words());
                let len = u32::try_from(words.len()).expect("key words fit u32") - start;
                let path = match &item.shape {
                    ShapeData::Path { elements, .. } => Some(elements.clone()),
                    _ => None,
                };
                let geom = match &item.geom {
                    CachedGeom::Edges(e) => CachedGeom::Edges(e.clone()),
                    CachedGeom::LongPolyline(p) => CachedGeom::LongPolyline(Arc::clone(p)),
                };
                let hash = key.digest();
                let entry = Entry {
                    key: (start, len),
                    path,
                    geom,
                };
                if let Some(&slot) = index.get(&hash) {
                    entries[slot as usize] = entry;
                } else {
                    let slot = u32::try_from(entries.len()).expect("entry count fits u32");
                    entries.push(entry);
                    index.insert(hash, slot);
                }
            }
            BuiltIndex {
                index,
                entries,
                words,
            }
        })
    }

    pub fn resolve(
        &self,
        shape: &ShapeData,
        stroke: Option<&kurbo::Stroke>,
        transform: Affine,
        scratch: &mut EdgeScratch,
        pool: Option<&rayon::ThreadPool>,
        flatten: impl FnOnce(&mut EdgeScratch) -> Option<CompileMode>,
    ) -> Option<Resolved> {
        if self.may_contain_linear(transform)
            && let Some(key) = Key::new(shape, stroke, transform)
        {
            let built = self.built_index();
            let hash = key.digest();
            if let Some(&slot) = built.index.get(&hash) {
                let entry = &built.entries[slot as usize];
                if let CachedGeom::Edges(edges) = &entry.geom
                    && entry.matches(&key, &built.words)
                {
                    return Some(Resolved {
                        edges: edges.clone(),
                    });
                }
            }
        }
        let mode = flatten(scratch)?;
        Some(Resolved {
            edges: EdgeTiles::compile_scratch_edges(scratch, mode, pool),
        })
    }

    /// Reuses an offered [`LongPolyline`](super::lower::LongPolyline) whose
    /// shape, stroke, and linear transform match bit for bit.
    pub fn resolve_long_polyline(
        &self,
        shape: &ShapeData,
        stroke: &kurbo::Stroke,
        transform: Affine,
    ) -> Option<Arc<super::lower::LongPolyline>> {
        if !self.may_contain_linear(transform) {
            return None;
        }
        let key = Key::new(shape, Some(stroke), transform)?;
        let built = self.built_index();
        let hash = key.digest();
        let &slot = built.index.get(&hash)?;
        let entry = &built.entries[slot as usize];
        if let CachedGeom::LongPolyline(poly) = &entry.geom
            && entry.matches(&key, &built.words)
        {
            return Some(Arc::clone(poly));
        }
        None
    }

    /// Takes back the uniquely-owned heap storage of a staged [`LongPolyline`]
    /// whose linear transform differs from `transform` (so it cannot match this
    /// frame's transform), allowing the caller to reuse its `Vec` allocations
    /// without per-frame `mmap`/`munmap` churn.
    pub fn take_recyclable_long_polyline(
        &mut self,
        transform: Affine,
    ) -> Option<super::lower::LongPolyline> {
        if self.built.get().is_some() {
            return None;
        }
        let target = linear_bits(transform);
        let pos = self.staged.iter().position(|item| {
            item.linear != target
                && matches!(&item.geom, CachedGeom::LongPolyline(p) if Arc::strong_count(p) == 1)
        })?;
        let removed = self.staged.swap_remove(pos);
        if self.staged.is_empty() {
            self.single_linear = None;
            self.mixed_linear = false;
        }
        match removed.geom {
            CachedGeom::LongPolyline(arc) => Arc::try_unwrap(arc).ok(),
            CachedGeom::Edges(_) => None,
        }
    }

    /// Starts offering the draws of a content of `n` ops.
    pub const fn offers(&mut self, n: usize) -> Offers<'_> {
        Offers {
            cache: self,
            reserve: n,
        }
    }

    /// Drops the frame's table after lowering completes.
    pub fn finish_frame(&mut self) {
        self.clear();
    }

    /// Drops every entry and the table itself.
    pub fn clear(&mut self) {
        self.staged = Vec::new();
        self.built = OnceLock::new();
        self.single_linear = None;
        self.mixed_linear = false;
    }

    /// Heap bytes the table holds, and any edges or path elements only an
    /// entry still references. Zero between frames.
    pub fn bytes(&self) -> u64 {
        let mut bytes = (self.staged.capacity() * size_of::<Staged>()) as u64;
        for item in &self.staged {
            match &item.geom {
                CachedGeom::Edges(edges) if edges.strong_count() == 1 => {
                    bytes += edges.heap_bytes();
                }
                CachedGeom::LongPolyline(poly) if Arc::strong_count(poly) == 1 => {
                    bytes += poly.heap_bytes();
                }
                CachedGeom::Edges(_) | CachedGeom::LongPolyline(_) => {}
            }
            if let ShapeData::Path { elements, .. } = &item.shape
                && Arc::strong_count(elements) == 1
            {
                bytes += (elements.len() * size_of::<PathEl>()) as u64;
            }
        }
        if let Some(built) = self.built.get() {
            bytes += (built.index.capacity() * (size_of::<(u64, u32)>() + size_of::<u8>())
                + built.entries.capacity() * size_of::<Entry>()
                + built.words.capacity() * size_of::<u64>()) as u64;
        }
        bytes
    }
}

impl Offers<'_> {
    fn insert(
        &mut self,
        shape: &ShapeData,
        stroke: Option<&kurbo::Stroke>,
        transform: Affine,
        geom: CachedGeom,
    ) {
        if matches!(shape, ShapeData::Ellipse(_)) {
            return;
        }
        let linear = linear_bits(transform);
        if self.reserve != 0 {
            let n = std::mem::take(&mut self.reserve);
            self.cache.staged.reserve(n);
        }
        if self.cache.built.get().is_some() {
            self.cache.built = OnceLock::new();
        }
        if !self.cache.mixed_linear {
            match self.cache.single_linear {
                None => self.cache.single_linear = Some(linear),
                Some(prev) if prev != linear => self.cache.mixed_linear = true,
                Some(_) => {}
            }
        }
        self.cache.staged.push(Staged {
            shape: shape.clone(),
            stroke: stroke.cloned(),
            linear,
            geom,
        });
    }

    /// Offers the frame edges of a draw of `shape` under `transform`
    /// (stroked by `stroke` when set) whose realization is being dropped,
    /// for the rest of the frame.
    pub fn offer(
        &mut self,
        shape: &ShapeData,
        stroke: Option<&kurbo::Stroke>,
        transform: Affine,
        edges: &EdgeTiles,
    ) {
        self.insert(shape, stroke, transform, CachedGeom::Edges(edges.clone()));
    }

    /// Offers a pre-bucketed long-polyline stroke whose realization is being
    /// dropped, for reuse across translations with the same linear transform.
    pub fn offer_long_polyline(
        &mut self,
        shape: &ShapeData,
        stroke: Option<&kurbo::Stroke>,
        transform: Affine,
        poly: &Arc<super::lower::LongPolyline>,
    ) {
        self.insert(
            shape,
            stroke,
            transform,
            CachedGeom::LongPolyline(Arc::clone(poly)),
        );
    }
}

/// A draw's translation-normalized frame. Geometry and its disjointness
/// proof depend only on shape, stroke and the transform's linear part.
/// Device placement adds the fixed offset without changing retained edges.
///
/// The shape is first moved so that the corner of its box — its bounds or a
/// path's control box, grown by the stroke's reach — sits at the origin, the space strokes are
/// outlined in. The linear part then maps it, and an integral shift puts
/// the mapped box at `1` or more on both axes: like geometry on a surface,
/// every frame coordinate is positive and away from zero, where the
/// pre-sweep disjointness proof requires ordinates of at least `2^-6`.
pub struct Frame {
    corner: Vec2,
    map: Affine,
    /// The device position of the frame's origin.
    pub offset: Fixed,
}

impl Frame {
    /// The frame of `shape`, stroked by `stroke` when set, drawn under
    /// `transform`.
    pub fn new(shape: &ShapeData, stroke: Option<&kurbo::Stroke>, transform: Affine) -> Self {
        let reach = stroke.map_or(0.0, stroke_reach);
        let bounds = control_bounds(shape).inflate(reach, reach);
        let corner = bounds.origin().to_vec2();
        let [a, b, c, d, _, _] = transform.as_coeffs();
        let linear = Affine::new([a, b, c, d, 0.0, 0.0]);
        let size = bounds.size();
        let low = [
            (size.width, 0.0),
            (0.0, size.height),
            (size.width, size.height),
        ]
        .into_iter()
        .map(|p| linear * Point::from(p))
        .fold(Point::ORIGIN, |m, p| Point::new(m.x.min(p.x), m.y.min(p.y)));
        let shift = Vec2::new(1.0 - low.x.floor(), 1.0 - low.y.floor());
        let at = transform * corner.to_point() - shift;
        Self {
            corner,
            map: Affine::translate(shift) * linear,
            offset: Fixed::new([at.x, at.y]),
        }
    }

    /// `path`, in shape space, moved so the box's corner sits at the
    /// origin: the space strokes are outlined in.
    pub fn anchored(&self, mut path: BezPath) -> BezPath {
        path.apply_affine(Affine::translate(-self.corner));
        path
    }

    /// An anchored `path` mapped into the frame.
    pub fn map(&self, path: BezPath) -> BezPath {
        self.map * path
    }

    /// Maps a content-space point directly into the frame.
    #[inline]
    pub fn map_point(&self, p: Point) -> Point {
        self.map * (p - self.corner)
    }

    /// Maps a content-space displacement vector by the frame's linear part.
    #[inline]
    pub fn map_vec(&self, vec: Vec2) -> Vec2 {
        let [a, b, c, d, _, _] = self.map.as_coeffs();
        Vec2::new(a.mul_add(vec.x, c * vec.y), b.mul_add(vec.x, d * vec.y))
    }
}

/// A box containing `shape`: a path's control box, which holds its curves
/// without solving for their extrema, or the shape's own bounds.
fn control_bounds(shape: &ShapeData) -> kurbo::Rect {
    let ShapeData::Path { elements, .. } = shape else {
        return shape.bounds();
    };
    let mut points = elements.iter().flat_map(|el| element_parts(el).1);
    points.next().map_or(kurbo::Rect::ZERO, |first| {
        points.fold(kurbo::Rect::from_points(first, first), |r, p| r.union_pt(p))
    })
}

/// How far `stroke`'s outline reaches from its centreline: half the width,
/// times the miter limit for miter joins and `√2` for square caps.
fn stroke_reach(stroke: &kurbo::Stroke) -> f64 {
    let mut factor: f64 = 1.0;
    if stroke.join == kurbo::Join::Miter {
        factor = factor.max(stroke.miter_limit);
    }
    if [stroke.start_cap, stroke.end_cap].contains(&kurbo::Cap::Square) {
        factor = factor.max(std::f64::consts::SQRT_2);
    }
    stroke.width * 0.5 * factor
}

/// Whether `a` and `b` have the same linear part, bit for bit: the frame
/// geometry of a draw under one is the frame geometry under the other.
pub fn same_linear(a: Affine, b: Affine) -> bool {
    linear_bits(a) == linear_bits(b)
}

/// The linear part of `transform` as exact words.
fn linear_bits(transform: Affine) -> [u64; 4] {
    let [a, b, c, d, _, _] = transform.as_coeffs();
    [a, b, c, d].map(f64::to_bits)
}

/// A draw's geometry key, borrowed: the frame geometry does not depend on
/// the transform's translation. Ellipses have none: kurbo keeps their
/// affine private, so they cannot be compared bit for bit.
struct Key<'a> {
    shape: &'a ShapeData,
    stroke: Option<&'a kurbo::Stroke>,
    linear: [u64; 4],
}

impl<'a> Key<'a> {
    fn new(
        shape: &'a ShapeData,
        stroke: Option<&'a kurbo::Stroke>,
        transform: Affine,
    ) -> Option<Self> {
        (!matches!(shape, ShapeData::Ellipse(_))).then(|| Self {
            shape,
            stroke,
            linear: linear_bits(transform),
        })
    }

    fn digest(&self) -> u64 {
        key_hash(self.shape, self.stroke, &self.linear)
    }

    /// The key as a word stream: the four linear words, the stroke tag
    /// and its words, then the shape's tag and rule or its scalar fields.
    /// A path's elements are not words: they compare through
    /// `Entry::path`.
    fn words(&self) -> impl Iterator<Item = u64> + '_ {
        self.linear
            .into_iter()
            .chain([u64::from(self.stroke.is_some())])
            .chain(self.stroke.into_iter().flat_map(stroke_words))
            .chain(shape_words(self.shape))
    }
}

impl Entry {
    /// Whether the entry was offered under `key`: the key's words compare
    /// one at a time — never a slice compare — and a path's elements
    /// compare by `Arc` identity or element-wise.
    fn matches(&self, key: &Key<'_>, words: &[u64]) -> bool {
        let (start, len) = (self.key.0 as usize, self.key.1 as usize);
        words[start..start + len].iter().copied().eq(key.words())
            && match (&self.path, key.shape) {
                (Some(a), ShapeData::Path { elements, .. }) => {
                    Arc::ptr_eq(a, elements) || elements_eq(a, elements)
                }
                (Some(_), _) | (None, ShapeData::Path { .. }) => false,
                (None, _) => true,
            }
    }
}

fn key_hash(shape: &ShapeData, stroke: Option<&kurbo::Stroke>, linear: &[u64; 4]) -> u64 {
    let mut hasher = FxHasher::default();
    linear.hash(&mut hasher);
    match stroke {
        Some(stroke) => {
            1u8.hash(&mut hasher);
            for word in stroke_words(stroke) {
                word.hash(&mut hasher);
            }
        }
        None => 0u8.hash(&mut hasher),
    }
    shape_hash(shape, &mut hasher);
    hasher.finish()
}

/// Every field of `stroke` as exact words.
fn stroke_words(stroke: &kurbo::Stroke) -> impl Iterator<Item = u64> + '_ {
    [
        stroke.width.to_bits(),
        stroke.miter_limit.to_bits(),
        stroke.dash_offset.to_bits(),
        stroke.join as u64,
        stroke.start_cap as u64,
        stroke.end_cap as u64,
    ]
    .into_iter()
    .chain(stroke.dash_pattern.iter().map(|d| d.to_bits()))
}

/// The scalar fields of a shape without a path, as exact words.
fn scalar_words(shape: &ShapeData) -> ArrayVec<u64, 14> {
    let point = |p: Point| [p.x.to_bits(), p.y.to_bits()];
    let rect = |r: kurbo::Rect| {
        [
            r.x0.to_bits(),
            r.y0.to_bits(),
            r.x1.to_bits(),
            r.y1.to_bits(),
        ]
    };
    let radii = |r: kurbo::RoundedRectRadii| {
        [
            r.top_left.to_bits(),
            r.top_right.to_bits(),
            r.bottom_right.to_bits(),
            r.bottom_left.to_bits(),
        ]
    };
    let mut words = ArrayVec::new();
    match shape {
        ShapeData::Rect(r) => {
            words.push(0);
            words.extend(rect(*r));
        }
        ShapeData::RoundedRect(r) => {
            words.push(1);
            words.extend(rect(r.rect()));
            words.extend(radii(r.radii()));
        }
        ShapeData::Continuous(c) => {
            words.push(2);
            words.extend(rect(c.rect));
            words.extend(radii(c.radii));
            words.push(c.smoothing.to_bits());
        }
        ShapeData::Circle(c) => {
            words.push(3);
            words.extend(point(c.center));
            words.push(c.radius.to_bits());
        }
        ShapeData::Line(l) => {
            words.push(4);
            words.extend(point(l.p0));
            words.extend(point(l.p1));
        }
        ShapeData::Ellipse(_) | ShapeData::Path { .. } => {
            unreachable!("ellipses are not cached and paths compare by element")
        }
    }
    words
}

fn shape_hash(shape: &ShapeData, hasher: &mut FxHasher) {
    match shape {
        ShapeData::Path { elements, rule } => {
            5u64.hash(hasher);
            (*rule as u8).hash(hasher);
            for el in elements.iter() {
                let (verb, points) = element_parts(el);
                verb.hash(hasher);
                for p in points {
                    p.x.to_bits().hash(hasher);
                    p.y.to_bits().hash(hasher);
                }
            }
        }
        shape => scalar_words(shape).hash(hasher),
    }
}

/// The shape's key words: a path's tag and fill rule — its elements
/// compare through the entry's `path` — or `scalar_words` for a shape
/// without a path.
fn shape_words(shape: &ShapeData) -> ArrayVec<u64, 14> {
    let mut words = ArrayVec::new();
    match shape {
        ShapeData::Path { rule, .. } => {
            words.push(5);
            words.push(*rule as u64);
        }
        shape => words = scalar_words(shape),
    }
    words
}

/// Two path element lists, element by element.
fn elements_eq(a: &[PathEl], b: &[PathEl]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            let ((vx, px), (vy, py)) = (element_parts(x), element_parts(y));
            vx == vy
                && px
                    .iter()
                    .zip(&py)
                    .all(|(p, q)| p.x.to_bits() == q.x.to_bits() && p.y.to_bits() == q.y.to_bits())
        })
}

/// A path element's verb and its points.
fn element_parts(el: &PathEl) -> (u8, ArrayVec<Point, 3>) {
    let mut points = ArrayVec::new();
    let verb = match *el {
        PathEl::MoveTo(p) => {
            points.push(p);
            0
        }
        PathEl::LineTo(p) => {
            points.push(p);
            1
        }
        PathEl::QuadTo(c, p) => {
            points.extend([c, p]);
            2
        }
        PathEl::CurveTo(c0, c1, p) => {
            points.extend([c0, c1, p]);
            3
        }
        PathEl::ClosePath => 4,
    };
    (verb, points)
}
