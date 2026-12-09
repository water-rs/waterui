//! Shared command-span bookkeeping for retained backend lowering.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::num::NonZeroU32;
use std::ops::Range;

use kurbo::Affine;
use smallvec::SmallVec;
use waterui_contract::contract_violation;

use crate::{
    BlendMode, Command, Dirty, DisplayList, FillRule, Group, RenderError, ShapeData, TextLayouts,
};

mod disjoint;
pub mod hidden;
pub mod memory;
pub mod projective;
pub mod rounded_box;
pub mod scanline;
pub mod shadow;

/// `shape`'s outline flattened to `tolerance` where it is curved, with its
/// fill rule; `None` for a shape without area (a line).
#[must_use]
pub fn shape_outline(shape: &ShapeData, tolerance: f64) -> Option<(kurbo::BezPath, FillRule)> {
    use kurbo::Shape as _;
    match shape {
        ShapeData::Rect(r) => Some((r.to_path(tolerance), FillRule::NonZero)),
        ShapeData::RoundedRect(r) => Some((r.to_path(tolerance), FillRule::NonZero)),
        ShapeData::Continuous(c) => Some((c.to_path(tolerance), FillRule::NonZero)),
        ShapeData::Circle(c) => Some((c.to_path(tolerance), FillRule::NonZero)),
        ShapeData::Ellipse(e) => {
            let mut path = e.to_path(tolerance);
            path.close_path();
            Some((path, FillRule::NonZero))
        }
        ShapeData::Line(_) => None,
        ShapeData::Path { elements, rule } => {
            Some((kurbo::BezPath::from_vec(elements.to_vec()), *rule))
        }
    }
}

/// Reject a `stroke` whose dash state is not a meaningful pattern.
///
/// A negative or non-finite pattern entry, a pattern whose entries sum to
/// zero, and a non-finite dash offset are invalid input. `kurbo::stroke`
/// feeds every non-empty pattern to `dash_iter` unchecked, so each
/// backend validates before lowering selects a route.
///
/// # Errors
/// Returns [`RenderError::Render`] for an invalid dash pattern or a
/// non-finite dash offset.
pub fn check_dashes(stroke: &kurbo::Stroke) -> Result<(), RenderError> {
    let pattern = &stroke.dash_pattern;
    if pattern.iter().any(|dash| !dash.is_finite() || *dash < 0.0)
        || (!pattern.is_empty() && pattern.iter().sum::<f64>() <= 0.0)
    {
        return Err(RenderError::Render("invalid dash pattern".into()));
    }
    if !stroke.dash_offset.is_finite() {
        return Err(RenderError::Render("non-finite dash offset".into()));
    }
    Ok(())
}

/// A backend operation whose scope indices can be relocated during a patch.
pub trait Operation {
    /// Matching close index for a scope opener.
    fn end_mut(&mut self) -> Option<&mut u32>;
    /// Whether replacing this operation preserves the command/pass structure.
    fn same_structure(&self, other: &Self) -> bool;
    /// If this operation opens a retained picture scope whose body was compiled
    /// in picture-local coordinates for `picture`, updates its ambient
    /// placement transform to `ambient` in place and returns `true`.
    fn update_picture_transform(&mut self, _picture: &crate::Picture, _ambient: Affine) -> bool {
        false
    }
}

/// The backend-specific part of content lowering. Layer state is deliberately
/// absent: it is applied to the retained operations at composition time.
pub trait Compiler {
    /// Retained operation representation.
    type Op: Operation;
    /// Backend lowering error.
    type Error;
    /// Lower one drawing command (scope and picture commands are walked here).
    ///
    /// # Errors
    /// Returns a backend error for unsupported or invalid content.
    fn draw(
        &mut self,
        command: &Command,
        ambient: Affine,
        ops: &mut Vec<Self::Op>,
    ) -> Result<(), Self::Error>;
    /// Lower a command with its index in the root source list, when it belongs
    /// to that list. Nested pictures and expanded glyphs have no root index.
    ///
    /// # Errors
    /// Propagates the backend compiler's error.
    fn draw_at(
        &mut self,
        command: &Command,
        ambient: Affine,
        ops: &mut Vec<Self::Op>,
        _source: Option<usize>,
    ) -> Result<(), Self::Error> {
        self.draw(command, ambient, ops)
    }

    /// Open a clip scope; its matching end is filled by the walker.
    ///
    /// # Errors
    /// Returns a backend error for unsupported or invalid content.
    fn clip(&mut self, shape: &ShapeData, ambient: Affine) -> Result<Self::Op, Self::Error>;
    /// Open a group, or omit isolation when the group is a pass-through.
    /// `isolate` forces isolation for a group that would otherwise compose
    /// in place: a blended descendant group must composite against this
    /// group's own raster, not the parent's.
    ///
    /// # Errors
    /// Returns a backend error for unsupported or invalid content.
    fn group(&mut self, group: &Group, isolate: bool) -> Result<Option<Self::Op>, Self::Error>;
    /// Preserve a nested picture boundary when the backend retains its raster.
    /// Returning `None` keeps the ordinary inline command traversal.
    ///
    /// # Errors
    /// Propagates the backend compiler's error.
    fn picture(
        &mut self,
        _picture: &crate::Picture,
        _ambient: Affine,
    ) -> Result<Option<Self::Op>, Self::Error> {
        Ok(None)
    }

    /// Close a retained scope.
    fn end(&mut self) -> Self::Op;
}

#[derive(Clone, Debug)]
struct Span {
    ops: Range<u32>,
    ambient: Affine,
}

/// Retained backend operations and the source commands that produced them.
#[derive(Debug)]
pub struct Lowered<T> {
    /// Draws and paired scopes in painter order.
    pub ops: Vec<T>,
    spans: Vec<Span>,
    /// Whether the operations open a picture scope. Only a full walk can add
    /// or remove one: a patch preserves every operation's kind.
    pictures: bool,
}

impl<T: Operation> Lowered<T> {
    /// Resolve all commands once, recording their operation spans.
    ///
    /// # Errors
    /// Propagates the backend compiler's error.
    pub fn full<C: Compiler<Op = T>>(
        list: &DisplayList,
        compiler: &mut C,
        text: &TextLayouts,
    ) -> Result<Self, C::Error> {
        let mut lowered = Self {
            ops: Vec::with_capacity(list.len()),
            spans: Vec::with_capacity(list.len()),
            pictures: false,
        };
        lowered.refill(list, compiler, text)?;
        Ok(lowered)
    }

    fn refill<C: Compiler<Op = T>>(
        &mut self,
        list: &DisplayList,
        compiler: &mut C,
        text: &TextLayouts,
    ) -> Result<(), C::Error> {
        self.ops.clear();
        self.spans.clear();
        self.pictures = walk(
            Source { list, text },
            0..list.len(),
            Affine::IDENTITY,
            compiler,
            &mut self.ops,
            &mut self.spans,
            true,
        )?;
        Ok(())
    }

    /// Patch dirty command spans in place. `None` means the operation count or
    /// pass structure changed and this layer was rebuilt. Otherwise the returned
    /// operation ranges identify precisely which device realizations expired.
    ///
    /// # Errors
    /// Propagates the backend compiler's error.
    ///
    /// # Panics
    /// When dirty ranges refer to another list or the lowered op count exceeds u32.
    pub fn patch<C: Compiler<Op = T>>(
        &mut self,
        list: &DisplayList,
        dirty: &Dirty,
        compiler: &mut C,
        text: &TextLayouts,
    ) -> Result<Option<Vec<Range<usize>>>, C::Error> {
        let mut patches = Vec::new();
        for range in dirty.ranges() {
            let range = range.start as usize..range.end as usize;
            if range.clone().all(|idx| {
                matches!(&list.commands()[idx], Command::Picture { .. })
                    && self.spans[idx].ops.start < self.spans[idx].ops.end
            }) {
                let mut fast_ok = true;
                let patch_mark = patches.len();
                for idx in range.clone() {
                    let Command::Picture { picture, transform } = &list.commands()[idx] else {
                        unreachable!("checked Command::Picture above");
                    };
                    let lo = self.spans[idx].ops.start as usize;
                    let inner = self.spans[idx].ambient * *transform;
                    if self.ops[lo].update_picture_transform(picture, inner) {
                        patches.push(lo..lo + 1);
                    } else {
                        fast_ok = false;
                        break;
                    }
                }
                if fast_ok {
                    continue;
                }
                patches.truncate(patch_mark);
            }
            let mut ops = Vec::new();
            let mut spans = Vec::with_capacity(range.len());
            walk(
                Source { list, text },
                range.clone(),
                self.spans[range.start].ambient,
                compiler,
                &mut ops,
                &mut spans,
                true,
            )?;
            let lo = self.spans[range.start].ops.start as usize;
            let hi = self.spans[range.end - 1].ops.end as usize;
            let old_spans = &self.spans[range.clone()];
            if hi - lo != ops.len()
                || old_spans
                    .iter()
                    .zip(&spans)
                    .any(|(a, b)| a.ops.len() != b.ops.len())
                || self.ops[lo..hi]
                    .iter()
                    .zip(&ops)
                    .any(|(a, b)| !a.same_structure(b))
            {
                *self = Self::full(list, compiler, text)?;
                return Ok(None);
            }
            let offset = u32::try_from(lo).expect("op index fits u32");
            for op in &mut ops {
                if let Some(end) = op.end_mut() {
                    *end += offset;
                }
            }
            for (dst, src) in self.ops[lo..hi].iter_mut().zip(ops) {
                *dst = src;
            }
            for (dst, mut src) in self.spans[range].iter_mut().zip(spans) {
                src.ops = src.ops.start + offset..src.ops.end + offset;
                *dst = src;
            }
            patches.push(lo..hi);
        }
        Ok(Some(patches))
    }
}

impl<T> Lowered<T> {
    /// Heap bytes of the operation and span buffers, including each
    /// operation's own allocations as reported by `nested`.
    fn heap_bytes(&self, mut nested: impl FnMut(&T) -> u64) -> u64 {
        let mut bytes = (self.ops.capacity() * size_of::<T>()
            + self.spans.capacity() * size_of::<Span>()) as u64;
        for op in &self.ops {
            bytes += nested(op);
        }
        bytes
    }
}

/// Append a nested picture or an expanded colour glyph. Its operations belong
/// to the enclosing source command's span.
///
/// # Errors
/// Propagates the backend compiler's error.
pub fn append<C: Compiler>(
    list: &DisplayList,
    ambient: Affine,
    compiler: &mut C,
    ops: &mut Vec<C::Op>,
) -> Result<(), C::Error> {
    append_with(list, ambient, compiler, &TextLayouts::default(), ops)
}

/// [`append`] for content that may draw registered text layouts.
fn append_with<C: Compiler>(
    list: &DisplayList,
    ambient: Affine,
    compiler: &mut C,
    text: &TextLayouts,
    ops: &mut Vec<C::Op>,
) -> Result<(), C::Error> {
    let mut spans = Vec::with_capacity(list.len());
    walk(
        Source { list, text },
        0..list.len(),
        ambient,
        compiler,
        ops,
        &mut spans,
        false,
    )?;
    Ok(())
}

/// A display list and the text layouts its `Command::Text`s may name.
#[derive(Clone, Copy)]
struct Source<'a> {
    list: &'a DisplayList,
    text: &'a TextLayouts,
}

/// Lowers `range` of `source`'s list, returning whether it opened a picture
/// scope.
fn walk<C: Compiler>(
    source: Source<'_>,
    range: Range<usize>,
    ambient: Affine,
    compiler: &mut C,
    ops: &mut Vec<C::Op>,
    spans: &mut Vec<Span>,
    root: bool,
) -> Result<bool, C::Error> {
    let Source { list, text } = source;
    let mut pictures = false;
    let mut i = range.start;
    while i < range.end {
        let start = u32::try_from(ops.len()).expect("op index fits u32");
        let scope = match &list.commands()[i] {
            Command::BeginTransform { transform, end } => {
                Some((*end as usize, ambient * *transform, None))
            }
            Command::BeginClip { shape, end } => {
                Some((*end as usize, ambient, Some(compiler.clip(shape, ambient)?)))
            }
            Command::BeginGroup { group, end } => {
                // A pass-through group still isolates when a descendant
                // group blends: without it the descendant's composite would
                // land on the parent's raster, not the group's own.
                let isolate = group.blend == BlendMode::Normal
                    && group.opacity >= 1.0
                    && group.filter.is_none()
                    && crate::display_list::blends_within(list, i + 1..*end as usize);
                Some((*end as usize, ambient, compiler.group(group, isolate)?))
            }
            Command::Picture { picture, transform } => {
                let inner = ambient * *transform;
                let opener = compiler.picture(picture, inner)?;
                let emitted = opener.is_some();
                pictures |= emitted;
                ops.extend(opener);
                let body_ambient = if emitted { Affine::IDENTITY } else { inner };
                append_with(picture.display_list(), body_ambient, compiler, text, ops)?;
                if emitted {
                    let close = u32::try_from(ops.len()).expect("op index fits u32");
                    *ops[start as usize]
                        .end_mut()
                        .expect("picture opener has an end") = close;
                    ops.push(compiler.end());
                }
                None
            }
            Command::Text {
                layout,
                transform,
                paint,
            } => {
                let expansion = text.expand(*layout, paint.as_ref());
                append_with(
                    expansion.display_list(),
                    ambient * *transform,
                    compiler,
                    text,
                    ops,
                )?;
                None
            }
            Command::End => unreachable!("validated scopes consume their end"),
            command => {
                compiler.draw_at(command, ambient, ops, root.then_some(i))?;
                None
            }
        };
        if let Some((end, inner, opener)) = scope {
            let emitted = opener.is_some();
            ops.extend(opener);
            spans.push(Span {
                ops: start..u32::try_from(ops.len()).expect("op index fits u32"),
                ambient,
            });
            pictures |= walk(source, i + 1..end, inner, compiler, ops, spans, root)?;
            let close = u32::try_from(ops.len()).expect("op index fits u32");
            if emitted {
                *ops[start as usize]
                    .end_mut()
                    .expect("scope opener has an end") = close;
                ops.push(compiler.end());
            }
            spans.push(Span {
                ops: close..u32::try_from(ops.len()).expect("op index fits u32"),
                ambient: inner,
            });
            i = end + 1;
        } else {
            spans.push(Span {
                ops: start..u32::try_from(ops.len()).expect("op index fits u32"),
                ambient,
            });
            i += 1;
        }
    }
    Ok(pictures)
}

/// A retained device realization. Invalidation keeps the storage available for
/// the next patch, while a structural rebuild drops the command layout.
#[derive(Debug)]
pub struct Realization<T> {
    /// Device data and its placement key.
    pub data: Option<T>,
    /// Whether the source operations still match this realization.
    pub valid: bool,
}

impl<T> Default for Realization<T> {
    fn default() -> Self {
        Self {
            data: None,
            valid: false,
        }
    }
}

/// What one [`Content::prepare`] did and found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prepared {
    /// Source commands lowered by this call.
    pub commands: u32,
    /// Whether the prepared operations open a picture scope, which happens
    /// only where the compiler preserved a picture boundary.
    pub pictures: bool,
}

/// One layer's display list, accumulated dirty commands, and retained output.
#[derive(Debug)]
pub struct Content<O, E> {
    live: bool,
    rebuild: bool,
    list: crate::Picture,
    dirty: Dirty,
    lowered: Option<Lowered<O>>,
    emissions: Vec<Realization<E>>,
}

impl<O: Operation, E> Content<O, E> {
    /// Start an unprepared layer.
    #[must_use]
    pub fn new(list: crate::Picture) -> Self {
        Self {
            live: true,
            rebuild: false,
            list,
            dirty: Dirty::default(),
            lowered: None,
            emissions: Vec::new(),
        }
    }

    /// Replace source commands, returning the previous picture and whether it changed.
    /// Equivalent content retains preparation, including any pending slot updates.
    pub fn replace(&mut self, list: crate::Picture) -> (crate::Picture, bool) {
        self.live = true;
        let changed = self.list != list;
        let previous = std::mem::replace(&mut self.list, list);
        if !changed {
            return (previous, false);
        }
        self.dirty = Dirty::default();
        self.emissions.clear();
        if let Some(lowered) = &mut self.lowered {
            lowered.ops.clear();
            lowered.spans.clear();
        }
        self.rebuild = true;
        (previous, true)
    }

    /// Extract the retained source picture.
    #[must_use]
    pub fn into_picture(self) -> crate::Picture {
        self.list
    }

    /// Retain immutable picture content, which cannot accept slot updates.
    #[must_use]
    pub fn picture(picture: crate::Picture) -> Self {
        Self {
            live: false,
            ..Self::new(picture)
        }
    }

    /// Discard compiled resource references after a resource is removed.
    pub fn invalidate(&mut self) {
        self.lowered = None;
        self.emissions.clear();
    }

    /// Whether the current source commands, slot updates applied and nested
    /// pictures included, sample `resource`.
    #[must_use]
    pub fn references(&self, resource: crate::ResourceId, text: &TextLayouts) -> bool {
        text.samples(self.list.display_list(), resource)
    }

    /// Current prepared operations and the source they index. Dirty or
    /// unprepared content has no current operations. Backends can inspect
    /// stable content without compiling it a second time.
    #[must_use]
    pub fn current(&self) -> Option<(&[O], &DisplayList)> {
        if self.rebuild || !self.dirty.is_empty() {
            return None;
        }
        self.lowered
            .as_ref()
            .map(|lowered| (lowered.ops.as_slice(), self.list.display_list()))
    }

    /// Discard compiled resource references after image `id`'s pixels were
    /// replaced behind the same id. Lowering resolves an image's dimensions,
    /// and on some backends its storage, into the retained operations, so
    /// content that samples `id` is lowered again. Content with pending slot
    /// updates is discarded too: its operations were compiled from operands
    /// the updates have since replaced, and those may still reference `id`.
    /// Returns whether anything was discarded.
    pub fn invalidate_image(&mut self, id: crate::ImageId) -> bool {
        let stale = self.lowered.is_some()
            && (!self.dirty.is_empty()
                || self
                    .list
                    .display_list()
                    .references(crate::ResourceId::Image(id)));
        if stale {
            self.invalidate();
        }
        stale
    }

    /// Apply a structural edit of live content: its splices change the
    /// command structure, so the content is lowered again at the next
    /// prepare, as after a replacement, while the layer keeps it.
    ///
    /// # Contract
    /// An edit targeting immutable picture content is a contract violation;
    /// the content stays as it is.
    pub fn edit(&mut self, edit: crate::Edit) {
        if !self.live {
            contract_violation!(
                "a structural edit targets immutable picture content; the edit is dropped"
            );
            return;
        }
        self.list.edit(edit);
        self.dirty = Dirty::default();
        self.emissions.clear();
        if let Some(lowered) = &mut self.lowered {
            lowered.ops.clear();
            lowered.spans.clear();
        }
        self.rebuild = true;
    }

    /// Accumulate every commit arriving before the next render.
    ///
    /// # Contract
    /// Slot updates targeting immutable picture content are a contract
    /// violation; the content stays as it is.
    pub fn update(&mut self, updates: Vec<crate::SlotUpdate>) {
        if !self.live {
            contract_violation!(
                "slot update targets immutable picture content; the updates are dropped"
            );
            return;
        }
        self.dirty.union(self.list.apply(updates));
    }

    /// Resolve dirty source commands.
    ///
    /// # Errors
    /// Propagates the backend compiler's error.
    ///
    /// # Panics
    /// When the command count exceeds u32.
    pub fn prepare<C: Compiler<Op = O>>(
        &mut self,
        compiler: &mut C,
        text: &TextLayouts,
    ) -> Result<Prepared, C::Error> {
        let count;
        let pictures;
        if self.rebuild
            && let Some(lowered) = &mut self.lowered
        {
            lowered.refill(self.list.display_list(), compiler, text)?;
            self.emissions
                .resize_with(lowered.ops.len(), Realization::default);
            self.dirty = Dirty::default();
            self.rebuild = false;
            return Ok(Prepared {
                commands: u32::try_from(self.list.display_list().len())
                    .expect("command count fits u32"),
                pictures: lowered.pictures,
            });
        }
        if let Some(lowered) = &mut self.lowered {
            if self.dirty.is_empty() {
                return Ok(Prepared {
                    commands: 0,
                    pictures: lowered.pictures,
                });
            }
            if let Some(patches) =
                lowered.patch(self.list.display_list(), &self.dirty, compiler, text)?
            {
                for range in patches {
                    for emission in &mut self.emissions[range] {
                        emission.valid = false;
                    }
                }
                count = self.dirty.ranges().iter().map(|r| r.end - r.start).sum();
            } else {
                self.emissions.clear();
                self.emissions
                    .resize_with(lowered.ops.len(), Realization::default);
                count =
                    u32::try_from(self.list.display_list().len()).expect("command count fits u32");
            }
            pictures = lowered.pictures;
        } else {
            let lowered = Lowered::full(self.list.display_list(), compiler, text)?;
            self.emissions
                .resize_with(lowered.ops.len(), Realization::default);
            pictures = lowered.pictures;
            self.lowered = Some(lowered);
            count = u32::try_from(self.list.display_list().len()).expect("command count fits u32");
        }
        self.dirty = Dirty::default();
        self.rebuild = false;
        Ok(Prepared {
            commands: count,
            pictures,
        })
    }

    /// The prepared ops and their independently mutable device realizations.
    ///
    /// # Panics
    /// When composition runs before preparation.
    pub fn prepared(&mut self) -> (&[O], &mut [Realization<E>]) {
        let (ops, emissions, _) = self.prepared_source();
        (ops, emissions)
    }

    /// Prepared operations, their device output, and the source they may index.
    ///
    /// # Panics
    /// When composition runs before preparation.
    pub fn prepared_source(&mut self) -> (&[O], &mut [Realization<E>], &DisplayList) {
        (
            &self
                .lowered
                .as_ref()
                .expect("content prepared before composition")
                .ops,
            &mut self.emissions,
            self.list.display_list(),
        )
    }

    /// Retained device realizations, including invalid entries awaiting replacement.
    /// Backends use this read-only view for residency accounting without preparing content.
    #[must_use]
    pub fn realizations(&self) -> &[Realization<E>] {
        &self.emissions
    }

    /// Release device coverage without re-lowering content on the next frame.
    pub fn trim(&mut self) {
        self.emissions
            .iter_mut()
            .for_each(|entry| *entry = Realization::default());
    }

    /// Heap bytes retained by this content: the source list, the lowered
    /// operations and the device realizations. `command`, `op` and
    /// `emission` report each element's own heap allocations.
    ///
    /// The source list is an `Arc`: contents shared with another layer's
    /// picture are counted at each retain.
    pub fn heap_bytes(
        &self,
        mut command: impl FnMut(&Command) -> u64,
        mut op: impl FnMut(&O) -> u64,
        mut emission: impl FnMut(&E) -> u64,
    ) -> u64 {
        let mut bytes = self.list.display_list().heap_bytes(&mut command)
            + (self.emissions.capacity() * size_of::<Realization<E>>()) as u64;
        if let Some(lowered) = &self.lowered {
            bytes += lowered.heap_bytes(&mut op);
        }
        for entry in &self.emissions {
            if let Some(data) = &entry.data {
                bytes += emission(data);
            }
        }
        bytes
    }
}

/// Comparison epsilon for sweep positions and boundary times.
const EPS: f64 = 1e-9;

/// Multiply-add that uses hardware FMA where available (`aarch64`, `fma`) and
/// inline IEEE-754 `a * b + c` on baseline targets where `f64::mul_add` lowers
/// to an out-of-line libm `fma` call.
#[expect(
    clippy::inline_always,
    reason = "hot inner-loop arithmetic in x_at and sweep bounds"
)]
#[inline(always)]
const fn mul_add_fast(a: f64, b: f64, c: f64) -> f64 {
    #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
    {
        a.mul_add(b, c)
    }
    #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
    {
        #[expect(
            clippy::suboptimal_flops,
            reason = "avoid software libm fma call on targets without hardware FMA"
        )]
        {
            a * b + c
        }
    }
}

/// One non-horizontal segment normalized to run top-to-bottom in `f64`.
#[derive(Clone, Copy)]
struct Seg {
    /// X at the top endpoint.
    x0: f64,
    /// Top y.
    y0: f64,
    /// Bottom y.
    y1: f64,
    /// dx/dy.
    slope: f64,
    /// Signed winding deposit: +1 downward, -1 upward.
    dir: f64,
}

impl Seg {
    #[inline]
    fn x_at(&self, y: f64) -> f64 {
        self.slope.mul_add(y - self.y0, self.x0)
    }

    fn step(&self) -> i16 {
        if self.dir > 0.0 { 1 } else { -1 }
    }
}

/// Crossing ordinate of the pair `(p, q)` evaluated in operand order.
/// The expression is not symmetric in its operands, so an event is
/// always evaluated in the pair's current `active` order — the order
/// the old per-band midpoint sort would produce, which is the operand
/// order its crossing scan used.
#[inline]
fn xing_y(p: &Seg, q: &Seg) -> f64 {
    // p.x0 + p.slope*(y-p.y0) == q.x0 + q.slope*(y-q.y0)
    q.slope.mul_add(q.y0, p.slope.mul_add(-p.y0, p.x0) - q.x0) / (q.slope - p.slope)
}

/// Bound on the distance between a pair event's stored ordinate and the
/// true crossing, given `m_glob` — the maximum intermediate magnitude
/// over all segments. It grows with `|appr|` more slowly than `appr`
/// itself, so a heap head beyond a target plus this bound ends the
/// scan: nothing after it can reach the target either.
fn xing_err(appr: f64, m_glob: f64) -> f64 {
    (m_glob + appr.abs()) * (64.0 * f64::EPSILON)
}

/// (Ordinate, left, right, split-detectable, adjacency generation).
type Crossing = (Split, u32, u32, u8, u32);

/// Crossing ordinate of the pair adjacent in `active` order `(p, q)`,
/// pushed as a pending event. Below a pair's crossing the smaller-slope
/// segment sits left, so a pair stored `(p, q)` with `sp.slope < sq.slope`
/// is in post-cross orientation and also gets a `posts` entry: a later
/// band whose midpoint drops below the crossing may have to revert it.
/// Events carry a `det` flag: only a pair whose slopes differ by more
/// than `EPS` can produce a band split (the old scan skipped the rest),
/// but every non-parallel pair still changes order when its crossing
/// passes, so near-parallel pairs get order events without the flag.
/// Exactly parallel pairs never cross: their per-band order comes from
/// the midpoint keys alone — rounding makes coincident pairs flip
/// arbitrarily — and they go on `eqs` to be re-checked each band.
#[expect(
    clippy::cast_possible_truncation,
    clippy::too_many_arguments,
    reason = "segment counts stay under u32; the queues and adjacency owner describe one sweep"
)]
fn push_xing(
    xings: &mut BinaryHeap<Reverse<Crossing>>,
    posts: &mut BinaryHeap<(Split, u32, u32, u32)>,
    eqs: &mut SmallVec<[(u32, u32); 4]>,
    active: &Active,
    segs: &[Seg],
    p: usize,
    q: usize,
    m_glob: f64,
) {
    let (sp, sq) = (&segs[p], &segs[q]);
    let ds = sp.slope - sq.slope;
    if ds == 0.0 {
        // Parallel segments keep a constant x offset, so only a pair
        // whose offset is within rounding distance of zero can ever
        // flip its midpoint-key order — those go on `eqs` to be
        // re-checked each band; anything clearly apart keeps its
        // order permanently and needs no event.
        let gap = sp.slope.mul_add(sq.y0 - sp.y0, sp.x0 - sq.x0);
        let bound = (m_glob + gap.abs()) * (256.0 * f64::EPSILON);
        if gap.abs() <= bound {
            eqs.push((p as u32, q as u32));
        }
        return;
    }
    // A crossing of the infinite lines is irrelevant when these finite
    // segments stay in left-to-right order throughout their shared span.
    // Their separation is linear: its minimum is at the bottom when they
    // converge and at the top when they diverge. Leave near-coincident
    // pairs to the event machinery, including its rounded midpoint order.
    let y = if ds > 0.0 {
        sp.y1.min(sq.y1)
    } else {
        sp.y0.max(sq.y0)
    };
    let gap = sq.x_at(y) - sp.x_at(y);
    let magnitude = mul_add_fast(sp.slope.abs() + sq.slope.abs(), y.abs(), m_glob);
    if gap > magnitude * (256.0 * f64::EPSILON) {
        return;
    }
    let appr = xing_y(sp, sq);
    if !appr.is_finite() {
        return;
    }
    let det = u8::from(ds.abs() > EPS);
    let stamp = active.state[p].neighbours.generation;
    xings.push(Reverse((Split(appr), p as u32, q as u32, det, stamp)));
    if sp.slope < sq.slope {
        // Popped once the band's midpoint reaches below the ordinate:
        // the pair could need reverting to pre-cross order. The stored
        // threshold is `appr` plus the ordinate's error bound — after
        // the first check in order, the entry is re-keyed to that `ym`
        // so only a still-lower band re-examines it.
        let err = if det != 0 {
            xing_err(appr, m_glob)
        } else {
            (m_glob + appr.abs()) * 1e-6
        };
        posts.push((Split(appr + err), p as u32, q as u32, stamp));
    }
}

/// Whether the pair — adjacent left-to-right as `(l, r)` — sorts
/// `(r, l)` at `ym`: the exact comparison the old midpoint sort
/// applied.
#[expect(
    clippy::float_cmp,
    reason = "exact key equality mirrors the sort's total_cmp tie-break"
)]
fn post_cross_at(l: &Seg, r: &Seg, ym: f64) -> bool {
    let (xl, xr) = (l.x_at(ym), r.x_at(ym));
    xr.total_cmp(&xl) == Ordering::Less
        || (xr == xl && r.slope.total_cmp(&l.slope) == Ordering::Less)
}

/// Target capacity of an `Active` chunk: insertions and removals
/// shift at most this many elements instead of the whole list.
const CHUNK: usize = 64;

/// Inside/outside state of a winding prefix under the fill rule.
fn inside_at(w: f64, rule: FillRule) -> bool {
    match rule {
        FillRule::NonZero => w != 0.0,
        FillRule::EvenOdd => w.rem_euclid(2.0) > 0.5,
    }
}

/// One-based segment identity; `Option<SegmentId>` occupies one u32.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SegmentId(NonZeroU32);

impl SegmentId {
    const fn new(index: u32) -> Self {
        Self(NonZeroU32::new(index + 1).expect("segment count is below u32::MAX"))
    }

    const fn index(self) -> u32 {
        self.0.get() - 1
    }
}

/// Links describe the current active order. Changing the right neighbour
/// advances the generation that owns this segment's crossing events.
#[derive(Clone, Copy)]
struct Neighbours {
    next: Option<SegmentId>,
    generation: u32,
    previous: Option<SegmentId>,
}

/// A stable chunk id and an in-chunk offset, bounded by 2*CHUNK.
#[derive(Clone, Copy)]
struct Position {
    chunk: NonZeroU32,
    offset: u8,
}

impl Position {
    fn new(chunk: u32, offset: usize) -> Self {
        Self {
            chunk: NonZeroU32::new(chunk + 1).expect("chunk count is below u32::MAX"),
            offset: u8::try_from(offset).expect("chunk offset is at most 2*CHUNK"),
        }
    }

    const fn chunk(self) -> usize {
        (self.chunk.get() - 1) as usize
    }
}

/// A run is either absent, live, or awaiting its final endpoint write.
/// Both present states own their edge and orientation.
#[derive(Clone, Copy, Default)]
enum BoundaryRun {
    #[default]
    Closed,
    Live {
        edge: u32,
        orient: bool,
    },
    Closing {
        edge: u32,
        orient: bool,
    },
}

impl BoundaryRun {
    const fn is_live(self) -> bool {
        matches!(self, Self::Live { .. })
    }

    const fn retire(&mut self) {
        if let Self::Live { edge, orient } = *self {
            *self = Self::Closing { edge, orient };
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "output coordinates are f32"
    )]
    fn finish(&mut self, seg: &Seg, y: f64, out: &mut [(f32, f32, f32, f32)]) {
        if let Self::Live { edge, orient } | Self::Closing { edge, orient } = std::mem::take(self) {
            let x = seg.x_at(y) as f32;
            let y = y as f32;
            let piece = &mut out[edge as usize];
            if orient {
                piece.2 = x;
                piece.3 = y;
            } else {
                piece.0 = x;
                piece.1 = y;
            }
        }
    }
}

/// Mutable sweep bookkeeping shares one allocation per input path.
#[derive(Clone, Copy)]
struct SegmentState {
    /// None after retirement. Admission and retirement phases refresh shifted
    /// offsets before returning control to the rest of the sweep.
    position: Option<Position>,
    neighbours: Neighbours,
    run: BoundaryRun,
    /// Slot in the immutable positional ordering of the join index.
    candidate: u32,
}

/// Chunked order-statistics list of the sweep's live segments.
/// Keeping the list as fixed-capacity chunks bounds each admission
/// and retirement to an in-chunk shift, and each chunk caches its
/// winding contribution — direction sum plus the local prefix range —
/// so emission can start at an edited offset and skip chunks whose
/// winding never reaches a fill boundary without rescanning their elements.
struct Active {
    /// Chunks in list order. A chunk's `id` is its slot in
    /// `order_pos`; splitting inserts a chunk without renumbering the
    /// ids cached in each segment's position.
    chunks: SmallVec<[Chunk; 1]>,
    state: Vec<SegmentState>,
    /// Chunk id → position in `chunks`.
    order_pos: SmallVec<[u32; 4]>,
    /// Next chunk id to hand out.
    next_id: u32,
    /// Fenwick tree over the chunks' (element count, direction sum)
    /// pairs — `ft[0]` unused; `ft[k]` covers the `lowbit(k)` chunks
    /// ending at `k`. Point updates are O(log n) so rank queries stay
    /// cheap through insert/remove without a per-edit rebuild.
    ft: SmallVec<[(u32, f64); 4]>,
    len: usize,
    /// Empty tombstone chunks kept in place — removing one would
    /// renumber `order_pos` for everything after it. Compacted once
    /// they dominate.
    empty: usize,
    /// Stable ids of chunks edited since the last emitted band.
    dirty: SmallVec<[u32; 4]>,
    /// Structural edits require a new chunk-order snapshot after emission.
    order_changed: bool,
    /// Extrema only decide whether resolution is necessary at all.
    /// Once overlap is established, maintaining them cannot affect output.
    track_extrema: bool,
}

/// The segment and its local winding prefix move together in a chunk.
#[derive(Clone, Copy)]
struct ActiveEntry {
    segment: u32,
    level: i16,
    step: i16,
}

/// Offsets stay fixed while a group of retirements unlinks its segments.
/// The chunk contains at most 128 entries; one bit records each removal.
/// Consuming this value packs the survivors and restores their positions.
struct RetiringChunk {
    index: usize,
    removed: u128,
}

#[derive(Default)]
struct Chunk {
    /// Stable identifier into `order_pos`.
    id: u32,
    els: Vec<ActiveEntry>,
    /// Sum of the elements' winding directions.
    ds: f64,
    /// Min and max of the local winding prefix — the running sum of
    /// directions after each element, starting from zero.
    mn: i16,
    mx: i16,
    /// Number of currently open boundary transitions in this chunk.
    live: usize,
    /// Winding entering this chunk at the last emission.
    base: f64,
    /// Whether this chunk has edits not yet consumed by an emission.
    dirty: bool,
    /// Admissions/removals invalidate local prefixes until emission.
    /// The direction sum and Fenwick totals remain current throughout.
    prefix_dirty: bool,
    /// First offset shifted by admissions, refreshed before retirement or
    /// crossing processing can read cached locations. None means current.
    positions_from: Option<u8>,
    /// Offsets whose `(chunk, offset)` position changed since the last
    /// `JoinIndex` publish (`start >= end` means none moved).
    moved_start: u8,
    moved_end: u8,
    /// Union of offsets edited since the last emission; MAX denotes a suffix.
    changed: Range<usize>,
}

impl Chunk {
    #[inline]
    fn mark_moved(&mut self, start: u8, end: u8) {
        if self.moved_start >= self.moved_end {
            self.moved_start = start;
            self.moved_end = end;
        } else {
            self.moved_start = self.moved_start.min(start);
            self.moved_end = self.moved_end.max(end);
        }
    }

    #[inline]
    const fn take_moved(&mut self) -> (u8, u8) {
        let range = (self.moved_start, self.moved_end);
        self.moved_start = 0;
        self.moved_end = 0;
        range
    }
}

impl Active {
    fn new(cap: usize) -> Self {
        Self {
            chunks: SmallVec::new(),
            state: vec![
                SegmentState {
                    position: None,
                    neighbours: Neighbours {
                        next: None,
                        generation: 0,
                        previous: None
                    },
                    run: BoundaryRun::Closed,
                    candidate: 0,
                };
                cap
            ],
            order_pos: SmallVec::new(),
            next_id: 0,
            ft: SmallVec::from_slice(&[(0, 0.0)]),
            len: 0,
            empty: 0,
            dirty: SmallVec::new(),
            order_changed: false,
            track_extrema: true,
        }
    }

    /// Each new adjacency owns its events. A pair that separates and
    /// rejoins cannot revive obsolete heap entries from its earlier life.
    fn link(&mut self, left: u32, right: Option<SegmentId>) {
        let entry = &mut self.state[left as usize].neighbours;
        if entry.next != right {
            entry.next = right;
            entry.generation += 1;
        }
    }

    fn adjacent(&self, left: u32, right: u32, generation: u32) -> bool {
        let state = &self.state[left as usize];
        state.position.is_some()
            && state.neighbours.next == Some(SegmentId::new(right))
            && state.neighbours.generation == generation
    }

    /// Each live adjacency owns its events. Reclaim superseded events
    /// before they accumulate behind a distant heap root. Rebuilding only
    /// after stale storage exceeds live order keeps the cost amortized over
    /// the edits that created those entries, without another allocation.
    fn discard_stale(
        &self,
        xings: &mut BinaryHeap<Reverse<Crossing>>,
        posts: &mut BinaryHeap<(Split, u32, u32, u32)>,
    ) {
        if xings.len() > 2 * self.len {
            xings.retain(|&Reverse((_, left, right, _, generation))| {
                self.adjacent(left, right, generation)
            });
        }
        if posts.len() > 2 * self.len {
            posts.retain(|&(_, left, right, generation)| self.adjacent(left, right, generation));
        }
    }

    fn position(&self, segment: u32) -> Position {
        self.state[segment as usize]
            .position
            .expect("active operation requires a live segment")
    }

    fn mark(&mut self, c: usize, range: Range<usize>) {
        let ch = &mut self.chunks[c];
        if ch.dirty {
            ch.changed.start = ch.changed.start.min(range.start);
            ch.changed.end = ch.changed.end.max(range.end);
        } else {
            ch.dirty = true;
            ch.changed = range;
            self.dirty.push(ch.id);
        }
    }

    /// Recompute a chunk's direction sum and local prefix range.
    fn recalc(&mut self, c: usize) {
        let ch = &mut self.chunks[c];
        let mut w = 0i16;
        ch.mn = 0;
        ch.mx = 0;
        for entry in &mut ch.els {
            w += entry.step;
            entry.level = w;
            ch.mn = ch.mn.min(w);
            ch.mx = ch.mx.max(w);
        }
        ch.ds = f64::from(w);
        ch.prefix_dirty = false;
    }

    /// Fenwick point update: add `(dc, dd)` to chunk `pos`.
    #[inline]
    fn fadd(&mut self, pos: usize, dc: i32, dd: f64) {
        let ft = self.ft.as_mut_slice();
        let mut k = pos + 1;
        while k < ft.len() {
            ft[k].0 = ft[k].0.wrapping_add_signed(dc);
            ft[k].1 += dd;
            k += k.isolate_lowest_one();
        }
    }

    /// Fenwick prefix over chunks `0..pos` — element count and
    /// direction sum of the chunks before `pos`.
    #[inline]
    fn fsum(&self, pos: usize) -> (u32, f64) {
        let ft = self.ft.as_slice();
        let mut k = pos;
        let (mut c, mut d) = (0u32, 0.0);
        while k > 0 {
            c += ft[k].0;
            d += ft[k].1;
            k &= k - 1;
        }
        (c, d)
    }

    /// Number of chunks whose combined length is `<= k` — the index
    /// of the chunk holding rank `k`.
    #[inline]
    fn flower(&self, k: u32) -> usize {
        let ft = self.ft.as_slice();
        let mut pos = 0usize;
        let mut k = k;
        let mut bit = ft.len().next_power_of_two() >> 1;
        while bit > 0 {
            let next = pos + bit;
            if next < ft.len() && ft[next].0 <= k {
                k -= ft[next].0;
                pos = next;
            }
            bit >>= 1;
        }
        pos
    }

    /// Rebuild the Fenwick tree after the `chunks` vec's shape
    /// changed (chunk insert, removal or compaction).
    fn rebuild_ft(&mut self) {
        self.order_changed = true;
        let n = self.chunks.len();
        self.ft.clear();
        self.ft.resize(n + 1, (0, 0.0));
        for i in 1..=n {
            let ch = &self.chunks[i - 1];
            self.ft[i].0 += u32::try_from(ch.els.len()).expect("a chunk holds at most 2*CHUNK");
            self.ft[i].1 += ch.ds;
            let j = i + i.isolate_lowest_one();
            if j <= n {
                let v = self.ft[i];
                self.ft[j].0 += v.0;
                self.ft[j].1 += v.1;
            }
        }
    }

    /// Position of the chunk holding rank `k`, and `k`'s offset in it.
    fn locate(&self, k: usize) -> (usize, usize) {
        if self.chunks.len() == 1 {
            return (0, k);
        }
        let c = self.flower(u32::try_from(k).expect("rank fits u32"));
        let base = self.fsum(c).0;
        (c, k - base as usize)
    }

    /// Segment at a rank.
    fn at(&self, r: usize) -> u32 {
        let (c, o) = self.locate(r);
        self.chunks[c].els[o].segment
    }

    /// Allocate a chunk id.
    const fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// First rank after the midpoint keys `(x_at(ym), slope) <= (xi, si)` —
    /// the stable admission position the old midpoint sort produced.
    #[expect(
        clippy::float_cmp,
        reason = "exact key equality mirrors the sort's tie-break"
    )]
    fn slot(&self, segs: &[Seg], ym: f64, xi: f64, si: f64) -> usize {
        let before = |e: u32| {
            let seg = &segs[e as usize];
            let x = seg.x_at(ym);
            x < xi || (x == xi && seg.slope <= si)
        };
        // Search chunk endpoints first, then the selected chunk. Empty
        // chunks inherit their predecessor's endpoint through the rank tree.
        let (mut lo, mut hi) = (0usize, self.chunks.len());
        while lo < hi {
            let mid = lo.midpoint(hi);
            let last = self.chunks[mid]
                .els
                .last()
                .map(|entry| entry.segment)
                .or_else(|| {
                    let rank = self.fsum(mid).0 as usize;
                    (rank > 0).then(|| self.at(rank - 1))
                });
            if last.is_none_or(before) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == self.chunks.len() {
            self.len
        } else {
            self.fsum(lo).0 as usize
                + self.chunks[lo]
                    .els
                    .partition_point(|entry| before(entry.segment))
        }
    }

    /// Insert during admission, splitting an overfull chunk. Cached offsets
    /// are refreshed when the admission phase finishes.
    fn insert(&mut self, segs: &[Seg], at: usize, e: u32) {
        self.link(e, (at < self.len).then(|| SegmentId::new(self.at(at))));
        let right = self.state[e as usize].neighbours.next;
        let left = if let Some(right) = right {
            self.state[right.index() as usize].neighbours.previous
        } else if self.len > 0 {
            Some(SegmentId::new(self.at(self.len - 1)))
        } else {
            None
        };
        self.state[e as usize].neighbours.previous = left;
        if let Some(right) = right {
            self.state[right.index() as usize].neighbours.previous = Some(SegmentId::new(e));
        }
        if let Some(left) = left {
            self.link(left.index(), Some(SegmentId::new(e)));
        }
        if self.chunks.is_empty() {
            let id = self.new_id();
            self.order_pos.push(0);
            self.chunks.push(Chunk {
                id,
                ..Chunk::default()
            });
            self.rebuild_ft();
        }
        let (c, o) = if at >= self.len {
            (
                self.chunks.len() - 1,
                self.chunks.last().map_or(0, |ch| ch.els.len()),
            )
        } else {
            self.locate(at)
        };
        if self.chunks[c].els.is_empty() && self.empty > 0 {
            self.empty -= 1;
        }
        self.chunks[c].els.insert(
            o,
            ActiveEntry {
                segment: e,
                level: 0,
                step: segs[e as usize].step(),
            },
        );
        self.mark(c, o..usize::MAX);
        self.len += 1;
        let position = Position::new(self.chunks[c].id, o);
        self.state[e as usize].position = Some(position);
        self.chunks[c].mark_moved(position.offset, u8::MAX);
        let from = &mut self.chunks[c].positions_from;
        *from = Some(from.map_or(position.offset, |old| old.min(position.offset)));
        self.fadd(c, 1, segs[e as usize].dir);
        self.chunks[c].ds += segs[e as usize].dir;
        self.chunks[c].prefix_dirty = true;
        if self.chunks[c].els.len() > 2 * CHUNK {
            let tail = self.chunks[c].els.split_off(CHUNK);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "CHUNK is 64, which fits in u8"
            )]
            {
                // Elements at `CHUNK..` moved into the new tail chunk; clamp
                // the prefix's moved span so `moved_start >= CHUNK` collapses.
                self.chunks[c].moved_end = self.chunks[c].moved_end.min(CHUNK as u8);
            }
            let live = tail
                .iter()
                .filter(|entry| self.state[entry.segment as usize].run.is_live())
                .count();
            self.chunks[c].live -= live;
            let id = self.new_id();
            self.chunks.insert(
                c + 1,
                Chunk {
                    id,
                    els: tail,
                    live,
                    positions_from: Some(0),
                    moved_start: 0,
                    moved_end: u8::MAX,
                    ..Chunk::default()
                },
            );
            if self.order_pos.len() <= id as usize {
                self.order_pos.resize(id as usize + 1, 0);
            }
            for p in c + 1..self.chunks.len() {
                self.order_pos[self.chunks[p].id as usize] =
                    u32::try_from(p).expect("chunk index fits u32");
            }
            self.recalc(c + 1);
            self.mark(c + 1, 0..usize::MAX);
            self.mark(c, 0..usize::MAX);
            self.recalc(c);
            self.rebuild_ft();
        }
    }

    /// Admit in midpoint-key order, then refresh shifted positions once.
    /// Admission searches and event creation use elements and neighbour links;
    /// neither reads a cached location until this phase has finished.
    #[expect(
        clippy::too_many_arguments,
        clippy::cast_possible_truncation,
        reason = "the admission phase owns the sweep queues; segment counts fit u32"
    )]
    fn admit_starting(
        &mut self,
        segs: &[Seg],
        ya: f64,
        ym: f64,
        next: &mut usize,
        retire: &mut BinaryHeap<Reverse<(Split, u32)>>,
        xings: &mut BinaryHeap<Reverse<Crossing>>,
        posts: &mut BinaryHeap<(Split, u32, u32, u32)>,
        eqs: &mut SmallVec<[(u32, u32); 4]>,
        m_glob: f64,
    ) {
        let first = *next;
        while *next < segs.len() && segs[*next].y0 <= ya + EPS {
            let i = *next;
            *next += 1;
            retire.push(Reverse((Split(segs[i].y1), i as u32)));
            // Equal midpoint keys are admitted after existing segments,
            // preserving the preceding sweep's stable sort order.
            let at = self.slot(segs, ym, segs[i].x_at(ym), segs[i].slope);
            self.insert(segs, at, i as u32);
            let neighbours = self.state[i].neighbours;
            if let Some(previous) = neighbours.previous {
                push_xing(
                    xings,
                    posts,
                    eqs,
                    self,
                    segs,
                    previous.index() as usize,
                    i,
                    m_glob,
                );
            }
            if let Some(next) = neighbours.next {
                push_xing(
                    xings,
                    posts,
                    eqs,
                    self,
                    segs,
                    i,
                    next.index() as usize,
                    m_glob,
                );
            }
        }
        if first != *next {
            for &id in &self.dirty {
                let ch = &mut self.chunks[self.order_pos[id as usize] as usize];
                if let Some(from) = ch.positions_from.take() {
                    for (offset, entry) in ch.els.iter().enumerate().skip(usize::from(from)) {
                        self.state[entry.segment as usize].position =
                            Some(Position::new(ch.id, offset));
                    }
                }
            }
        }
    }

    /// Unlink a segment immediately, deferring the chunk's physical shift.
    fn remove(&mut self, segs: &[Seg], e: u32, batch: &mut RetiringChunk) {
        let right = self.state[e as usize].neighbours.next;
        let left = self.state[e as usize].neighbours.previous;
        if let Some(right) = right {
            self.state[right.index() as usize].neighbours.previous = left;
        }
        if let Some(left) = left {
            self.link(left.index(), right);
        }
        self.link(e, None);
        self.state[e as usize].neighbours.previous = None;
        let p = self.position(e);
        let c = self.order_pos[p.chunk()] as usize;
        let o = usize::from(p.offset);
        batch.removed |= 1 << o;
        self.chunks[c].live -= usize::from(matches!(
            self.state[e as usize].run,
            BoundaryRun::Closing { .. }
        ));
        self.mark(c, o..usize::MAX);
        self.len -= 1;
        self.state[e as usize].position = None;
        self.fadd(c, -1, -segs[e as usize].dir);
        self.chunks[c].ds -= segs[e as usize].dir;
        self.chunks[c].prefix_dirty = true;
    }

    #[expect(
        clippy::needless_pass_by_value,
        clippy::cast_possible_truncation,
        reason = "packing consumes the offsets belonging to the unpacked chunk; offsets are <= 2*CHUNK"
    )]
    fn finish_retirements(&mut self, batch: RetiringChunk) {
        let ch = &mut self.chunks[batch.index];
        let first = batch.removed.trailing_zeros() as usize;
        ch.mark_moved(first as u8, u8::MAX);
        let chunk_nz = NonZeroU32::new(ch.id + 1).expect("chunk count is below u32::MAX");
        let state = self.state.as_mut_slice();
        let len = ch.els.len();
        if batch.removed.is_power_of_two() {
            // Single-element removal: shift suffix and update positions in one pass
            // without per-element bit tests or a separate memmove call.
            let new_len = len - 1;
            let els = ch.els.as_mut_slice();
            for offset in first..new_len {
                let entry = els[offset + 1];
                els[offset] = entry;
                state[entry.segment as usize].position = Some(Position {
                    chunk: chunk_nz,
                    offset: offset as u8,
                });
            }
            ch.els.truncate(new_len);
        } else {
            let els = ch.els.as_mut_slice();
            let mut offset = first;
            let mut mask = batch.removed >> (first + 1);
            // Preserve the untouched prefix and move each surviving suffix entry
            // once, instead of shifting it after every preceding retirement.
            for read in first + 1..len {
                if mask & 1 == 0 {
                    let entry = els[read];
                    els[offset] = entry;
                    state[entry.segment as usize].position = Some(Position {
                        chunk: chunk_nz,
                        offset: offset as u8,
                    });
                    offset += 1;
                }
                mask >>= 1;
            }
            ch.els.truncate(offset);
        }
        if ch.els.is_empty() {
            self.empty += 1;
            if self.empty * 4 > self.chunks.len() && self.chunks.len() > 8 {
                self.compact();
            }
        }
    }

    /// Heap order and adjacency events are unchanged. Only physical removal
    /// is batched, while the Fenwick counts track each logical retirement.
    #[expect(
        clippy::too_many_arguments,
        reason = "the retirement phase owns the sweep queues"
    )]
    fn retire_ending(
        &mut self,
        segs: &[Seg],
        ya: f64,
        retire: &mut BinaryHeap<Reverse<(Split, u32)>>,
        dead: &mut SmallVec<[(u32, u32); 4]>,
        retired: &mut SmallVec<[u32; 16]>,
        xings: &mut BinaryHeap<Reverse<Crossing>>,
        posts: &mut BinaryHeap<(Split, u32, u32, u32)>,
        eqs: &mut SmallVec<[(u32, u32); 4]>,
        m_glob: f64,
    ) {
        let mut batch: Option<RetiringChunk> = None;
        while let Some(&Reverse((Split(y1), e))) = retire.peek() {
            if y1 > ya + EPS {
                break;
            }
            retire.pop();
            let i = e as usize;
            let mut p = self.position(e);
            let mut c = self.order_pos[p.chunk()] as usize;
            if let Some(previous) = batch.take_if(|batch| batch.index != c) {
                self.finish_retirements(previous);
                // Packing an empty chunk can compact the list. The next
                // retirement then uses its newly assigned cached location.
                p = self.position(e);
                c = self.order_pos[p.chunk()] as usize;
            }
            let batch = batch.get_or_insert(RetiringChunk {
                index: c,
                removed: 0,
            });
            if self.state[i].run.is_live() {
                let before = (batch.removed & ((1 << p.offset) - 1)).count_ones();
                let rank = self.fsum(c).0 + u32::from(p.offset) - before;
                self.state[i].run.retire();
                dead.push((rank, e));
                retired.push(e);
            }
            let neighbours = self.state[i].neighbours;
            self.remove(segs, e, batch);
            if let (Some(previous), Some(next)) = (neighbours.previous, neighbours.next) {
                push_xing(
                    xings,
                    posts,
                    eqs,
                    self,
                    segs,
                    previous.index() as usize,
                    next.index() as usize,
                    m_glob,
                );
            }
        }
        if let Some(batch) = batch {
            self.finish_retirements(batch);
        }
    }

    /// Rebuild the list from the live elements, dropping tombstones.
    fn compact(&mut self) {
        let mut els = Vec::with_capacity(self.len);
        for ch in &self.chunks {
            els.extend_from_slice(&ch.els);
        }
        self.chunks.clear();
        self.dirty.clear();
        self.order_pos.clear();
        self.next_id = 0;
        for (i, part) in els.chunks(CHUNK).enumerate() {
            let id = self.new_id();
            for (offset, entry) in part.iter().enumerate() {
                self.state[entry.segment as usize].position = Some(Position::new(id, offset));
            }
            self.order_pos
                .push(u32::try_from(i).expect("chunk index fits u32"));
            self.chunks.push(Chunk {
                id,
                els: part.to_vec(),
                live: part
                    .iter()
                    .filter(|entry| self.state[entry.segment as usize].run.is_live())
                    .count(),
                moved_start: 0,
                moved_end: u8::MAX,
                ..Chunk::default()
            });
            let last = self.chunks.len() - 1;
            self.recalc(last);
            self.mark(last, 0..usize::MAX);
        }
        self.empty = 0;
        self.rebuild_ft();
    }

    /// Swap an adjacent pair using their cached locations and neighbours.
    fn swap_adj(&mut self, segs: &[Seg], x: u32, y: u32) {
        let (p0, p1) = (self.position(x), self.position(y));
        let (o0, o1) = (usize::from(p0.offset), usize::from(p1.offset));
        let (c0, c1) = (
            self.order_pos[p0.chunk()] as usize,
            self.order_pos[p1.chunk()] as usize,
        );
        self.mark(c0, o0..o0 + 1);
        self.mark(c1, o1..o1 + 1);
        self.chunks[c0].mark_moved(p0.offset, p0.offset + 1);
        self.chunks[c1].mark_moved(p1.offset, p1.offset + 1);
        let left = self.state[x as usize].neighbours.previous;
        let right = self.state[y as usize].neighbours.next;
        if let Some(left) = left {
            self.link(left.index(), Some(SegmentId::new(y)));
        }
        if let Some(right) = right {
            self.state[right.index() as usize].neighbours.previous = Some(SegmentId::new(x));
        }
        self.state[y as usize].neighbours.previous = left;
        self.state[x as usize].neighbours.previous = Some(SegmentId::new(y));
        self.link(x, right);
        self.link(y, Some(SegmentId::new(x)));
        if c0 == c1 {
            let old = self.chunks[c0].els[o0].level;
            let after = self.chunks[c0].els[o1].level;
            self.chunks[c0].els.swap(o0, o1);
            let dx = segs[x as usize].step();
            let dy = segs[y as usize].step();
            let ch = &mut self.chunks[c0];
            if !ch.prefix_dirty {
                ch.els[o1].level = after;
                ch.els[o0].level = old + dy - dx;
                // After overlap is known these bounds may be conservative:
                // retaining an old extremum only makes the skip less selective.
                ch.mn = ch.mn.min(ch.els[o0].level);
                ch.mx = ch.mx.max(ch.els[o0].level);
                if self.track_extrema {
                    ch.mn = 0;
                    ch.mx = 0;
                    for entry in &ch.els {
                        let w = entry.level;
                        ch.mn = ch.mn.min(w);
                        ch.mx = ch.mx.max(w);
                    }
                }
            }
        } else {
            let left = self.chunks[c0].els[o0];
            self.chunks[c0].els[o0] = self.chunks[c1].els[o1];
            self.chunks[c1].els[o1] = left;
            let (lx, ly) = (
                usize::from(self.state[x as usize].run.is_live()),
                usize::from(self.state[y as usize].run.is_live()),
            );
            self.chunks[c0].live = self.chunks[c0].live - lx + ly;
            self.chunks[c1].live = self.chunks[c1].live - ly + lx;
            let d = segs[y as usize].dir - segs[x as usize].dir;
            self.fadd(c0, 0, d);
            self.fadd(c1, 0, -d);
            self.chunks[c0].ds += d;
            self.chunks[c1].ds -= d;
            self.chunks[c0].prefix_dirty = true;
            self.chunks[c1].prefix_dirty = true;
        }
        self.state[x as usize].position = Some(Position::new(self.chunks[c1].id, o1));
        self.state[y as usize].position = Some(Position::new(self.chunks[c0].id, o0));
    }

    /// Global min and max winding prefix over all positions.
    fn w_minmax(&self) -> (f64, f64) {
        let mut wmin = 0.0f64;
        let mut wmax = 0.0f64;
        let mut base = 0.0;
        for ch in &self.chunks {
            if !ch.els.is_empty() {
                wmin = wmin.min(base + f64::from(ch.mn));
                wmax = wmax.max(base + f64::from(ch.mx));
            }
            base += ch.ds;
        }
        (wmin, wmax)
    }

    /// Edits change the prefix only until their direction deltas cancel.
    /// Unedited chunks with an unchanged incoming prefix keep all their
    /// boundary runs, without visiting their elements.
    #[expect(
        clippy::float_cmp,
        reason = "winding totals are exact sums of unit directions"
    )]
    fn changed_chunks(
        &mut self,
        rule: FillRule,
        changed: &mut SmallVec<[(usize, Range<usize>); 4]>,
    ) {
        self.dirty
            .sort_unstable_by_key(|&id| self.order_pos[id as usize]);
        let mut next = 0;
        while next < self.dirty.len() {
            let mut c = self.order_pos[self.dirty[next] as usize] as usize;
            let mut base = self.fsum(c).1;
            while c < self.chunks.len() {
                if self.chunks[c].prefix_dirty {
                    self.recalc(c);
                }
                let ch = &mut self.chunks[c];
                if !ch.dirty && ch.base == base {
                    break;
                }
                let buried = matches!(rule, FillRule::NonZero)
                    && ch.live == 0
                    && (base + f64::from(ch.mn) > 0.0 || base + f64::from(ch.mx) < 0.0);
                let range = if buried {
                    0..0
                } else if ch.base == base {
                    ch.changed.start.min(ch.els.len())..ch.changed.end.min(ch.els.len())
                } else {
                    0..ch.els.len()
                };
                ch.dirty = false;
                ch.base = base;
                base += ch.ds;
                if range.is_empty() {
                    let _ = ch.take_moved();
                } else {
                    changed.push((c, range));
                }
                c += 1;
            }
            while next < self.dirty.len()
                && (self.order_pos[self.dirty[next] as usize] as usize) < c
            {
                next += 1;
            }
        }
        self.dirty.clear();
    }
}

/// A continuation candidate retains the preceding emission's order and
/// edge even after its segment retires or moves in the active sweep.
#[derive(Clone, Copy)]
struct PreviousRun {
    edge: u32,
    chunk: u32,
    offset: u8,
    orient: bool,
}

/// A hierarchy of occupancy bits over immutable slots. Each upper bit
/// denotes a nonempty word below it; finding the next occupied slot skips
/// empty ranges in `O(log_64 n)`, without allocating during sweep updates.
struct Occupied {
    words: SmallVec<[u64; 1]>,
    levels: SmallVec<[Range<usize>; 6]>,
}

impl Occupied {
    fn new(slots: usize) -> Self {
        let mut levels = SmallVec::new();
        let mut total = 0;
        let mut size = slots.div_ceil(64);
        loop {
            levels.push(total..total + size);
            total += size;
            if size <= 1 {
                break;
            }
            size = size.div_ceil(64);
        }
        Self {
            words: smallvec::smallvec![0; total],
            levels,
        }
    }

    #[inline]
    fn set(&mut self, mut slot: usize, present: bool) {
        let words = self.words.as_mut_slice();
        for level in self.levels.as_slice() {
            let word = &mut words[level.start + slot / 64];
            let mask = 1 << (slot % 64);
            let was_empty = *word == 0;
            if present {
                *word |= mask;
            } else {
                *word &= !mask;
            }
            if (*word == 0) == was_empty {
                break;
            }
            slot /= 64;
        }
    }

    #[inline]
    fn next(&self, level: usize, from: usize) -> Option<usize> {
        let words = self.words.as_slice();
        let range = self.levels.as_slice().get(level)?;
        let word = from / 64;
        if word >= range.len() {
            return None;
        }
        let bits = words[range.start + word] & (u64::MAX << (from % 64));
        if bits != 0 {
            Some(word * 64 + bits.trailing_zeros() as usize)
        } else {
            let word = self.next(level + 1, word + 1)?;
            Some(word * 64 + words[range.start + word].trailing_zeros() as usize)
        }
    }
}

#[derive(Clone, Copy)]
struct JoinSlot {
    intercept: f64,
    segment: u32,
    snapshot: Option<NonZeroU32>,
}

#[derive(Clone, Copy)]
struct JoinSnapshot {
    previous: PreviousRun,
    slot: u32,
}

/// Previous-band runs, ordered once by the line's intercept at y=0.
/// Occupied slots refer to values in a dense snapshot array owned by this
/// index. Retirement swaps out a value and reuses its space; storage grows
/// only with the peak number of live boundaries, not the input path size.
/// Occupancy bits skip empty ranges without moving or rebuilding slots.
struct JoinIndex {
    slots: SmallVec<[JoinSlot; 4]>,
    snapshots: SmallVec<[JoinSnapshot; 4]>,
    occupied: Occupied,
    /// The path's slope range also bounds accepted slope differences.
    /// In particular, translating parallel lines far in y must not widen
    /// their positional window as though their slopes differed by EPS.
    slopes: (f64, f64),
}

impl JoinIndex {
    #[expect(clippy::cast_possible_truncation, reason = "segment counts fit u32")]
    fn new(segs: &[Seg], state: &mut [SegmentState]) -> Self {
        let mut slots: SmallVec<[JoinSlot; 4]> = (0..segs.len())
            .map(|i| JoinSlot {
                intercept: segs[i].x_at(0.0),
                segment: i as u32,
                snapshot: None,
            })
            .collect();
        slots.sort_unstable_by(|a, b| a.intercept.total_cmp(&b.intercept));
        for (rank, slot) in slots.iter().enumerate() {
            state[slot.segment as usize].candidate = rank as u32;
        }
        Self {
            slots,
            snapshots: SmallVec::new(),
            occupied: Occupied::new(segs.len()),
            slopes: segs
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), seg| {
                    (lo.min(seg.slope), hi.max(seg.slope))
                }),
        }
    }

    #[inline]
    #[expect(clippy::cast_possible_truncation, reason = "snapshot counts fit u32")]
    fn set_live(&mut self, slot: u32, previous: PreviousRun) {
        let index = slot as usize;
        let slots = self.slots.as_mut_slice();
        if let Some(snapshot) = slots[index].snapshot {
            self.snapshots.as_mut_slice()[snapshot.get() as usize - 1].previous = previous;
        } else {
            self.snapshots.push(JoinSnapshot { previous, slot });
            slots[index].snapshot = NonZeroU32::new(self.snapshots.len() as u32);
            self.occupied.set(index, true);
        }
    }

    #[inline]
    fn update_position(&mut self, slot: u32, chunk: u32, offset: u8) {
        if let Some(snapshot) = self.slots.as_slice()[slot as usize].snapshot {
            let prev = &mut self.snapshots.as_mut_slice()[snapshot.get() as usize - 1].previous;
            prev.chunk = chunk;
            prev.offset = offset;
        }
    }

    #[inline]
    fn remove(&mut self, slot: u32) {
        let index = slot as usize;
        let slots = self.slots.as_mut_slice();
        if let Some(snapshot) = slots[index].snapshot {
            let removed = snapshot.get() as usize - 1;
            self.snapshots.swap_remove(removed);
            if let Some(moved) = self.snapshots.as_slice().get(removed) {
                slots[moved.slot as usize].snapshot = Some(snapshot);
            }
            slots[index].snapshot = None;
            self.occupied.set(index, false);
        }
    }

    fn retire(&mut self, retired: &mut SmallVec<[u32; 16]>, state: &[SegmentState]) {
        for segment in retired.drain(..) {
            self.remove(state[segment as usize].candidate);
        }
    }

    /// Bound both position and slope before accepting a continuation.
    /// If the original rounded slope test accepts m, |m-s| < `next_up(EPS)`.
    /// For b = fma(m, -y0, x0), `x_at(t)` differs from b+m*t by at most a
    /// few ulps of |m*t| + |m*y0| + |x0| (including the rounded t-y0).
    /// `m_glob` bounds the latter two terms for every input segment. The
    /// factor 64 also covers reconstructing the query intercept and
    /// rounding the radius; outward-rounded endpoints enclose the window.
    /// The original endpoint and slope predicates still decide acceptance.
    #[expect(
        clippy::too_many_arguments,
        reason = "the previous-band join predicate and its numeric bound"
    )]
    fn find(
        &self,
        segs: &[Seg],
        slope: f64,
        x: f64,
        y: f64,
        orient: bool,
        order: &[u32],
        m_glob: f64,
    ) -> Option<u32> {
        let snapshots = self.snapshots.as_slice();
        if snapshots.is_empty() {
            return None;
        }
        let slots = self.slots.as_slice();
        let tol = EPS * (1.0 + x.abs());
        let spread = (self.slopes.0 - slope)
            .abs()
            .max((self.slopes.1 - slope).abs());
        let delta = spread.next_up().min(EPS.next_up());
        let magnitude = mul_add_fast(slope.abs() + delta, y.abs(), m_glob) + x.abs();
        let radius = mul_add_fast(
            magnitude,
            64.0 * f64::EPSILON,
            mul_add_fast(delta, y.abs(), tol),
        );
        let center = (-slope).mul_add(y, x);
        let low = (center - radius).next_down();
        let high = (center + radius).next_up();
        let first = slots.partition_point(|slot| slot.intercept < low);
        let mut next = self.occupied.next(0, first);
        let mut best: Option<((u32, u8), u32)> = None;
        while let Some(rank) = next {
            let slot = &slots[rank];
            if slot.intercept > high {
                break;
            }
            if let Some(snapshot) = slot.snapshot {
                let prev = snapshots[snapshot.get() as usize - 1].previous;
                let seg = &segs[slot.segment as usize];
                let xe = seg.x_at(y);
                if xe >= x - tol
                    && xe <= x + tol
                    && prev.orient == orient
                    && (seg.slope - slope).abs() <= EPS
                {
                    let position = (order[prev.chunk as usize], prev.offset);
                    if best.is_none_or(|(old, _)| position < old) {
                        best = Some((position, prev.edge));
                    }
                }
            }
            next = self.occupied.next(0, rank + 1);
        }
        best.map(|(_, edge)| edge)
    }
}

#[derive(Default)]
struct CrossingScratch {
    forward: SmallVec<[Reverse<Crossing>; 4]>,
    backward: SmallVec<[(Split, u32, u32, u32); 4]>,
}

/// Fix `active`'s inversions against the order at `ym`, which is the
/// order the old per-band sort produced. `xings` carries an event for
/// every pair adjacent in list order, keyed by the crossing ordinate
/// evaluated in that order; popping while an entry could still reach
/// `ym` covers every pair that must invert here. A live `(l, r)` pair
/// inverted at `ym` swaps in place; the swap leaves the pair ordered
/// `(r, l)` with the same crossing still ahead — its own re-queue plus
/// a `posts` entry let a later band with a lower midpoint revert it,
/// and the new outer neighbours get their own events. Entries that are
/// no longer adjacent are stale and dropped. `posts` is a max-heap of
/// swapped pairs: a band whose `ym` sits below a swapped pair's
/// crossing needs the pair reverted to pre-cross order, so entries
/// above `ym` are popped and un-swapped when their ordering at `ym`
/// says so.
#[expect(
    clippy::too_many_arguments,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    reason = "the sweep state is one borrow; segment counts stay under u32; eqs grows by push"
)]
fn drain_xings(
    xings: &mut BinaryHeap<Reverse<Crossing>>,
    posts: &mut BinaryHeap<(Split, u32, u32, u32)>,
    eqs: &mut SmallVec<[(u32, u32); 4]>,
    segs: &[Seg],
    active: &mut Active,
    ya: f64,
    ym: f64,
    m_glob: f64,
    scratch: &mut CrossingScratch,
) {
    // Alternate the passes until none moves anything: a forward swap
    // can join a pair that must revert, and a revert can join a pair
    // that must swap — the cascades settle the list into the exact
    // order the old sort produced at `ym`. Each swap dirties its positions.
    let mut check_eqs = true;
    loop {
        let mut moved = false;
        while let Some(&Reverse((Split(appr), l, r, det, stamp))) = xings.peek() {
            // For split-detectable pairs the stored ordinate sits within
            // `xing_err` of the true crossing; near-parallel pairs get a
            // wider bound, since the error scales with 1/|slope diff|.
            let err = if det != 0 {
                xing_err(appr, m_glob)
            } else {
                (m_glob + appr.abs()) * 1e-6
            };
            if appr - err > ym {
                break;
            }
            xings.pop();
            let (l, r) = (l as usize, r as usize);
            if !active.adjacent(l as u32, r as u32, stamp) {
                continue;
            }
            if post_cross_at(&segs[l], &segs[r], ym) {
                let left = active.state[l].neighbours.previous;
                let right = active.state[r].neighbours.next;
                moved = true;
                active.swap_adj(segs, l as u32, r as u32);
                if let Some(left) = left {
                    push_xing(
                        xings,
                        posts,
                        eqs,
                        active,
                        segs,
                        left.index() as usize,
                        r,
                        m_glob,
                    );
                }
                let back = xing_y(&segs[r], &segs[l]);
                xings.push(Reverse((
                    Split(back),
                    r as u32,
                    l as u32,
                    det,
                    active.state[r].neighbours.generation,
                )));
                posts.push((
                    Split(ym),
                    r as u32,
                    l as u32,
                    active.state[r].neighbours.generation,
                ));
                if let Some(right) = right {
                    push_xing(
                        xings,
                        posts,
                        eqs,
                        active,
                        segs,
                        l,
                        right.index() as usize,
                        m_glob,
                    );
                }
            } else if segs[l].slope > segs[r].slope || appr > ya {
                // A pre-cross pair is still waiting on its crossing, and
                // a crossing at or above `ya` can still split this band
                // — both stay queued. A post-cross pair already ordered
                // with its crossing behind the band is done: `posts`
                // covers any later dip below the crossing.
                scratch
                    .forward
                    .push(Reverse((Split(appr), l as u32, r as u32, det, stamp)));
            }
        }
        for e in scratch.forward.drain(..) {
            xings.push(e);
        }
        // Bands can revisit a lower `ym` after a split, reverting pairs
        // swapped or joined into post-cross order at a higher one: pop
        // every such pair whose recheck threshold is above this `ym` and
        // un-swap the ones still out of order.
        // Post-cross entries carry the ordinate below which their pair
        // needs re-checking — a fresh pair's crossing plus its error
        // bound, or once verified the `ym` it checked out at — so only
        // a band dipping below that pops them. A live pair still out
        // of order un-swaps; a correct one re-keys to this `ym`.
        while let Some(&(Split(t), b, a, stamp)) = posts.peek() {
            if t <= ym {
                break;
            }
            posts.pop();
            let (b, a) = (b as usize, a as usize);
            if !active.adjacent(b as u32, a as u32, stamp) {
                continue;
            }
            if post_cross_at(&segs[b], &segs[a], ym) {
                let left = active.state[b].neighbours.previous;
                let right = active.state[a].neighbours.next;
                moved = true;
                active.swap_adj(segs, b as u32, a as u32);
                if let Some(left) = left {
                    push_xing(
                        xings,
                        posts,
                        eqs,
                        active,
                        segs,
                        left.index() as usize,
                        a,
                        m_glob,
                    );
                }
                push_xing(xings, posts, eqs, active, segs, a, b, m_glob);
                if let Some(right) = right {
                    push_xing(
                        xings,
                        posts,
                        eqs,
                        active,
                        segs,
                        b,
                        right.index() as usize,
                        m_glob,
                    );
                }
            } else {
                scratch
                    .backward
                    .push((Split(ym), b as u32, a as u32, stamp));
            }
        }
        for e in scratch.backward.drain(..) {
            posts.push(e);
        }
        // Exactly-parallel pairs have no crossing to key an event on,
        // yet the old sort re-evaluated their midpoint keys every band
        // — coincident pairs flip on rounding noise — so each still-
        // adjacent one is re-checked against the order at `ym` here.
        // One pass per band suffices — a pair's ordering depends only
        // on its own two keys — so later iterations rescan only after
        // the pass itself swapped something.
        if check_eqs {
            check_eqs = false;
            let mut i = 0;
            while i < eqs.len() {
                let (e0, e1) = (eqs[i].0 as usize, eqs[i].1 as usize);
                if active.state[e0].position.is_none() || active.state[e1].position.is_none() {
                    eqs.swap_remove(i);
                    continue;
                }
                let (l, r) = if active.state[e0].neighbours.next == Some(SegmentId::new(e1 as u32))
                {
                    (e0, e1)
                } else if active.state[e1].neighbours.next == Some(SegmentId::new(e0 as u32)) {
                    (e1, e0)
                } else {
                    eqs.swap_remove(i);
                    continue;
                };
                if post_cross_at(&segs[l], &segs[r], ym) {
                    moved = true;
                    check_eqs = true;
                    let left = active.state[l].neighbours.previous;
                    let right = active.state[r].neighbours.next;
                    active.swap_adj(segs, l as u32, r as u32);
                    eqs[i] = (r as u32, l as u32);
                    if let Some(left) = left {
                        push_xing(
                            xings,
                            posts,
                            eqs,
                            active,
                            segs,
                            left.index() as usize,
                            r,
                            m_glob,
                        );
                    }
                    if let Some(right) = right {
                        push_xing(
                            xings,
                            posts,
                            eqs,
                            active,
                            segs,
                            l,
                            right.index() as usize,
                            m_glob,
                        );
                    }
                }
                i += 1;
            }
        }
        if !moved {
            break;
        }
    }
}

/// A band split point pending consumption, ordered by `f64::total_cmp`.
/// Only finite values are ever pushed: a crossing is inserted strictly
/// inside its band.
#[derive(Clone, Copy, Debug)]
struct Split(f64);

impl PartialEq for Split {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Split {}

impl PartialOrd for Split {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Split {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// What [`resolve_winding`] made of a path's flattened segments.
#[derive(Debug, PartialEq)]
pub enum Winding {
    /// The pre-sweep test proved that no overlapping region can exist, so
    /// the sweep was not run: draw the input as it is.
    Disjoint,
    /// The sweep ran and found no overlapping region: draw the input as it
    /// is.
    Unchanged,
    /// The boundary of the covered region, winding `0` or `1` everywhere:
    /// draw it under `NonZero` in place of the input.
    Resolved(Vec<(f32, f32, f32, f32)>),
}

impl Winding {
    /// The replacement segments, or `None` when the input stands.
    #[must_use]
    pub fn into_resolved(self) -> Option<Vec<(f32, f32, f32, f32)>> {
        match self {
            Self::Resolved(segments) => Some(segments),
            Self::Disjoint | Self::Unchanged => None,
        }
    }
}

/// Winding resolution before signed-area accumulation.
///
/// The area accumulator reads each pixel's net winding: overlapping
/// same-sign regions clamp (`0.6 + 0.6 -> 1.0`, losing the union's true
/// 0.84) and opposite-sign regions cancel — both wrong under `NonZero`,
/// and the raw winding can exceed any rule's range on self-overlapping
/// outlines (kurbo stroke output overlaps at joins and caps).
/// `resolve_winding` sweeps the flattened device-space segments left to
/// right inside crossing-free horizontal bands and emits each band's
/// inside/outside boundary edges, so every covered region carries
/// winding `1` and the accumulator becomes exact under `NonZero`.
///
/// An exact, conservative test runs first ([`proves_disjoint`]): when it proves
/// that no overlapping region can exist the sweep is skipped and the result
/// is [`Winding::Disjoint`], which the sweep would have answered with an
/// unchanged input. Either way an input without overlap keeps its original
/// segments and rule, leaving every non-overlapping scene bit-identical.
pub fn resolve_winding<S: Copy + Into<(f32, f32, f32, f32)>>(
    segments: &[S],
    rule: FillRule,
) -> Winding {
    let (disjoint, prepared) = disjoint::prepare(segments);
    if disjoint {
        return Winding::Disjoint;
    }
    sweep(prepared, rule).map_or(Winding::Unchanged, Winding::Resolved)
}

/// The exact pre-sweep test of [`resolve_winding`], for callers that need
/// the disjointness decision without the resolution.
///
/// `true` proves no overlapping region can exist, so signed-area
/// accumulation of `segments` is exact under either fill rule: it is
/// precisely the condition under which [`resolve_winding`] skips the
/// sweep and reports [`Winding::Disjoint`]. `false` is "in doubt", not
/// "overlapping" — only the sweep decides, so call [`resolve_winding`].
#[must_use]
pub fn proves_disjoint<S: Copy + Into<(f32, f32, f32, f32)>>(segments: &[S]) -> bool {
    disjoint::prepare(segments).0
}

/// The band sweep over `prepared` segments, normalized top to bottom in
/// input order; `None` when it finds no overlap.
#[expect(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "one sweep per design; emitted coordinates fit f32; key equality mirrors the sort; the winding prefix is a sum of unit directions, so its boundary test is an exact comparison"
)]
fn sweep(prepared: disjoint::Prepared, rule: FillRule) -> Option<Vec<(f32, f32, f32, f32)>> {
    if prepared.segs.is_empty() {
        return None;
    }
    // The segments in `y0` order, stable in input order, and the sorted,
    // deduplicated endpoint ordinates (`f32` bits): merged from the
    // pre-sweep test's ordered chain events rather than sorted again.
    // Endpoints came from f32 input; only calculated crossings need f64.
    let (segs, scratch, at) = prepared.into_ordered();
    let ys = &scratch[at..];
    let y_at = |i: usize| ys.get(i).map(|&bits| f64::from(f32::from_bits(bits)));

    // Output endpoints are never read by the sweep. Narrow each write,
    // preserving the last writer's bits without retaining an f64 copy.
    let mut out: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(segs.len());
    let mut overlap = false;
    // `next` admits segments as the sweep reaches their top. `active`
    // holds the live segments in left-to-right order just below the
    // current band's top — the same order the old per-band midpoint sort
    // produced, maintained incrementally instead of re-sorted every
    // band: a new segment is inserted at its position at the band top,
    // retirement removes in place, and order changes happen only at the
    // crossings the sweep detects (an adjacent pair swaps). Each segment's
    // state records its chunk and offset, and whether it has retired.
    // `retire` pops segments ending at or above the band top and
    // `xings` carries the crossing ordinate of every adjacent pair,
    // computed once when the pair forms — the earliest in-band crossing
    // is then the heap head rather than a full rescan, and pairs whose
    // crossing reaches the band top swap back into order.
    let mut next = 0usize;
    let mut active = Active::new(segs.len());
    let mut retire = BinaryHeap::<Reverse<(Split, u32)>>::new();
    let mut xings = BinaryHeap::<Reverse<Crossing>>::new();
    // Swapped pairs awaiting possible reversion when a later band's
    // midpoint sits below their crossing; max-heap keyed by the
    // ordinate in swapped order.
    let mut posts = BinaryHeap::<(Split, u32, u32, u32)>::new();
    let mut crossing_scratch = CrossingScratch::default();
    // Adjacent pairs with exactly equal slopes: no crossing exists to
    // key an event on, but the old sort still ordered them by their
    // midpoint keys each band, so they are re-checked per band.
    let mut eqs = SmallVec::<[(u32, u32); 4]>::new();
    // A positional index of the preceding band's transitions. Retirements
    // remain candidates until an emission completes; joins select by the
    // saved chunk and offset, preserving the previous emit order exactly.
    let mut candidates = JoinIndex::new(&segs, &mut active.state);
    let mut previous_order = SmallVec::<[u32; 4]>::new();
    let mut changed = SmallVec::<[(usize, Range<usize>); 4]>::new();
    let mut retired = SmallVec::<[u32; 16]>::new();
    let mut published = SmallVec::<[(u32, PreviousRun); 64]>::new();
    // Runs awaiting their final endpoint write, ordered by (rank, segment).
    let mut dead = SmallVec::<[(u32, u32); 4]>::new();
    // Previous processed and emitting band bottoms for deferred writes.
    let mut previous_yb = None;
    let mut last_yb = 0.0;
    // Band tops and bottoms: `cursor` walks the sorted endpoint list while
    // `pending` holds split points found inside bands. Every split a band
    // detects is strictly inside it, hence smaller than every boundary
    // still to come, so the next band bottom is always the smaller of the
    // two heads — the same sequence `ys.insert(band + 1, yc)` produced,
    // without an O(n) shift and re-run per insertion (issue #210). A band
    // bottom is consumed only once the band emits (or is skipped empty):
    // a split re-runs the band with the new, smaller boundary and the
    // deferred bottom becomes a later band's bottom, exactly as the
    // insertion left it. A split retry does not advance the processed or
    // emitted band bottoms used by continuation matching.
    let mut pending = BinaryHeap::<Reverse<Split>>::new();
    let mut cursor = 1usize;
    let mut ya = y_at(0).expect("a segment has ordinates");
    // A single operand-order bound for every pair event: the stored
    // heap ordinate sits within `xing_err` of the scan-order value for
    // any pair, so heads with ordinates beyond a target plus this bound
    // can never win and the pops below stop there.
    let m_glob = segs
        .iter()
        .fold(0.0f64, |m, s| m.max((s.slope * s.y0).abs()).max(s.x0.abs()));
    loop {
        let (yb, from_pending) = match pending.peek() {
            Some(&Reverse(Split(yc))) if y_at(cursor).is_none_or(|base| yc < base) => (yc, true),
            _ => match y_at(cursor) {
                Some(base) => (base, false),
                None => break,
            },
        };
        let ym = ya.midpoint(yb);
        // Expired edges must leave before ordering at the new midpoint:
        // their supporting lines may cross beyond their finite span,
        // where no crossing event is needed for coverage.
        active.retire_ending(
            &segs,
            ya,
            &mut retire,
            &mut dead,
            &mut retired,
            &mut xings,
            &mut posts,
            &mut eqs,
            m_glob,
        );
        // Order the surviving edges before binary-search admission.
        drain_xings(
            &mut xings,
            &mut posts,
            &mut eqs,
            &segs,
            &mut active,
            ya,
            ym,
            m_glob,
            &mut crossing_scratch,
        );
        active.admit_starting(
            &segs,
            ya,
            ym,
            &mut next,
            &mut retire,
            &mut xings,
            &mut posts,
            &mut eqs,
            m_glob,
        );
        // An edge shorter than the admission epsilon can also end at
        // this band top; it must never contribute a winding transition.
        active.retire_ending(
            &segs,
            ya,
            &mut retire,
            &mut dead,
            &mut retired,
            &mut xings,
            &mut posts,
            &mut eqs,
            m_glob,
        );
        active.discard_stale(&mut xings, &mut posts);
        // Transitions that died on retirement close their pieces in
        // the rank order they held while firing — each write is the
        // piece's endpoint at the previous band's bottom.
        dead.sort_by_key(|&(r, _)| r);
        for &(_, s) in &dead {
            let i = s as usize;
            active.state[i]
                .run
                .finish(&segs[i], previous_yb.unwrap_or(last_yb), &mut out);
        }
        dead.clear();
        if active.len == 0 {
            candidates.retire(&mut retired, &active.state);
            previous_yb = Some(yb);
            if from_pending {
                pending.pop();
            } else {
                cursor += 1;
            }
            ya = yb;
            continue;
        }
        // After the first drain the carried list is in `ym` order, and
        // admissions and retirements keep it there — inserts land at
        // their key position and removals join neighbours that were
        // already ordered — so no second drain is needed.
        // Split at the smallest crossing strictly inside the band.
        // `active` is now exactly the order the old midpoint sort
        // produced, so the adjacent-pair set and each crossing's
        // operand order match the old scan — the heap head is the
        // minimum without re-scoring.
        let mut split = None;
        while let Some(&Reverse((Split(appr), l, r, det, stamp))) = xings.peek() {
            if appr >= yb - EPS {
                break;
            }
            xings.pop();
            let (l, r) = (l as usize, r as usize);
            if !active.adjacent(l as u32, r as u32, stamp) {
                continue;
            }
            crossing_scratch
                .forward
                .push(Reverse((Split(appr), l as u32, r as u32, det, stamp)));
            if det != 0 && appr > ya + EPS {
                split = Some(appr);
                break;
            }
        }
        for e in crossing_scratch.forward.drain(..) {
            xings.push(e);
        }
        if let Some(yc) = split {
            pending.push(Reverse(Split(yc)));
            overlap = true;
            active.track_extrema = false;
            continue;
        }
        // Consume the boundary the band ends at: it stays in `pending`
        // while the band is split so the sweep revisits it in order.
        if from_pending {
            pending.pop();
        } else {
            cursor += 1;
        }
        // Visit edited chunks and stretches whose winding changed.
        // Unchanged runs keep firing without touching their edges.
        let pend = previous_yb.unwrap_or(last_yb);
        active.changed_chunks(rule, &mut changed);
        let state = active.state.as_mut_slice();
        let chunks = active.chunks.as_mut_slice();
        for (c, range) in &changed {
            let ch = &mut chunks[*c];
            let chunk_id = ch.id;
            let mut live = ch.live;
            let mut w = ch.base
                + if range.start == 0 {
                    0.0
                } else {
                    f64::from(ch.els[range.start - 1].level)
                };
            for (offset, entry) in ch.els[range.clone()].iter().enumerate() {
                let offset = range.start + offset;
                let e = entry.segment;
                let i = e as usize;
                let seg = &segs[i];
                let dir = seg.dir;
                let (l, now) = match rule {
                    FillRule::NonZero => {
                        // w is a sum of unit directions, so the
                        // boundary test is a direct comparison.
                        if dir > 0.0 {
                            (w != 0.0, w != -1.0)
                        } else {
                            (w != 0.0, w != 1.0)
                        }
                    }
                    FillRule::EvenOdd => (inside_at(w, rule), inside_at(w + dir, rule)),
                };
                w += dir;
                if l == now {
                    // No transition here any more: if the run was
                    // live, it died — its last firing was the
                    // previous band.
                    if state[i].run.is_live() {
                        live -= 1;
                        state[i].run.retire();
                        dead.push((0, e));
                        retired.push(e);
                    }
                    continue;
                }
                let was_live = state[i].run.is_live();
                if let BoundaryRun::Live { orient, .. } = state[i].run {
                    if orient == now {
                        // Same run keeps firing — its piece was
                        // already emitted; nothing changes.
                        continue;
                    }
                    // The orientation flipped: the old run's last
                    // firing was the previous band — close its piece.
                    state[i].run.finish(seg, pend, &mut out);
                }
                let xa = seg.x_at(ya);
                let edge = candidates
                    .find(&segs, seg.slope, xa, pend, now, &previous_order, m_glob)
                    .unwrap_or_else(|| {
                        let xb = seg.x_at(yb);
                        if now {
                            out.push((xa as f32, ya as f32, xb as f32, yb as f32));
                        } else {
                            out.push((xb as f32, yb as f32, xa as f32, ya as f32));
                        }
                        (out.len() - 1) as u32
                    });
                state[i].run = BoundaryRun::Live { edge, orient: now };
                published.push((
                    state[i].candidate,
                    PreviousRun {
                        edge,
                        orient: now,
                        chunk: chunk_id,
                        offset: offset as u8,
                    },
                ));
                live += usize::from(!was_live);
            }
            ch.live = live;
        }
        // Publish only after every new transition has queried the old
        // snapshot, including candidates retired during a split retry.
        candidates.retire(&mut retired, state);
        for (slot, previous) in published.drain(..) {
            candidates.set_live(slot, previous);
        }
        for (c, _) in &changed {
            let ch = &mut chunks[*c];
            let (moved_start, moved_end) = ch.take_moved();
            if ch.live == 0 || moved_start >= moved_end {
                continue;
            }
            let lo = usize::from(moved_start).min(ch.els.len());
            let hi = usize::from(moved_end).min(ch.els.len());
            if lo >= hi {
                continue;
            }
            let chunk_id = ch.id;
            for (offset, entry) in ch.els[lo..hi].iter().enumerate() {
                let i = entry.segment as usize;
                if state[i].run.is_live() {
                    candidates.update_position(state[i].candidate, chunk_id, (lo + offset) as u8);
                }
            }
        }
        changed.clear();
        if active.order_changed {
            previous_order.clear();
            previous_order.extend_from_slice(&active.order_pos);
            active.order_changed = false;
        }
        // Dying transitions close their pieces in rank order — the
        // chunk walk already yielded them that way.
        for &(_, s) in &dead {
            let i = s as usize;
            active.state[i].run.finish(&segs[i], pend, &mut out);
        }
        dead.clear();
        // A winding magnitude above one, or both signs in one band,
        // means regions overlap — only then is rewriting needed.
        if !overlap {
            let (wmin, wmax) = active.w_minmax();
            overlap = wmax >= 2.0 || wmin <= -2.0 || (wmin < 0.0 && wmax > 0.0);
            active.track_extrema = !overlap;
        }
        last_yb = yb;
        previous_yb = Some(yb);
        ya = yb;
    }
    // Transitions still live finalize at the last emitting band's
    // bottom — the old walk's last write — in rank order so the
    // last-emitted transition wins shared pieces.
    for r in 0..active.len {
        let i = active.at(r) as usize;
        if active.state[i].run.is_live() {
            active.state[i].run.finish(&segs[i], last_yb, &mut out);
        }
    }
    if !overlap {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Signed area of the region whose boundary is `edges`: on the
    /// winding-0/1 emitted set, Σ x̄·(y1−y0) is the shoelace vertical
    /// contribution and horizontal connectors carry no area.
    fn area(edges: &[(f32, f32, f32, f32)]) -> f64 {
        edges
            .iter()
            .map(|&(x0, y0, x1, y1)| f64::midpoint(x0.into(), x1.into()) * f64::from(y1 - y0))
            .sum()
    }

    fn square(x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<(f32, f32, f32, f32)> {
        vec![
            (x0, y0, x1, y0),
            (x1, y0, x1, y1),
            (x1, y1, x0, y1),
            (x0, y1, x0, y0),
        ]
    }

    /// `[0,3]²` and `[1.5,4.5]²`, same winding.
    fn overlapping_squares() -> Vec<(f32, f32, f32, f32)> {
        let mut segs = square(0.0, 0.0, 3.0, 3.0);
        segs.extend(square(1.5, 1.5, 4.5, 4.5));
        segs
    }

    /// 40 rectangles `[0,10]×[0.5i, 0.5i+5]`, all same winding.
    fn stacked_rectangles() -> Vec<(f32, f32, f32, f32)> {
        let mut segs = Vec::new();
        for i in 0..40u8 {
            let y = 0.5 * f32::from(i);
            segs.extend(square(0.0, y, 10.0, y + 5.0));
        }
        segs
    }

    /// Left slopes of about `-1e-25` and `1e-9` around a small inner
    /// rectangle.
    fn collinear_join() -> Vec<(f32, f32, f32, f32)> {
        vec![
            (0.0, 0.0, -1e-16, 1e9),
            (10.0, 1e9, 10.0, 0.0),
            (-1e-16, 1e9, 1.0, 2e9),
            (10.0, 2e9, 10.0, 1e9),
            (5.0, 5.0, 5.0, 6.0),
            (6.0, 6.0, 6.0, 5.0),
        ]
    }

    /// A self-crossing quad.
    fn bow_tie() -> Vec<(f32, f32, f32, f32)> {
        vec![
            (0.0, 0.0, 4.0, 4.0),
            (4.0, 4.0, 4.0, 0.0),
            (4.0, 0.0, 0.0, 4.0),
            (0.0, 4.0, 0.0, 0.0),
        ]
    }

    /// `[0,4]²` around `[1,3]²`, same winding.
    fn nested_squares() -> Vec<(f32, f32, f32, f32)> {
        let mut segs = square(0.0, 0.0, 4.0, 4.0);
        segs.extend(square(1.0, 1.0, 3.0, 3.0));
        segs
    }

    /// Two pairs crossing inside the band, the first at its top boundary.
    fn later_crossing() -> Vec<(f32, f32, f32, f32)> {
        vec![
            (0.0, 0.0, 4.0, 4.0),
            (1e-10, 0.0, -4.0, 4.0),
            (5.0, 0.0, 4.0, 4.0),
            (6.0, 0.0, 3.0, 4.0),
        ]
    }

    /// Verbatim segments from a stroked glyph, with a crossing that is
    /// non-adjacent at the band top.
    fn nonadjacent_crossing() -> Vec<(f32, f32, f32, f32)> {
        vec![
            (110.472_26, 43.915_257, 108.866_936, 27.915_59),
            (110.856_94, 27.715_923, 112.462_265, 43.715_59),
            (113.483_76, 27.452_364, 115.089_07, 43.452_03),
            (113.099_07, 43.651_7, 111.493_744, 27.652_03),
            (111.367_424, 42.820_42, 113.994_24, 42.55686),
            (113.994_24, 42.55686, 113.099_07, 43.651_7),
        ]
    }

    #[test]
    fn a_single_square_needs_no_resolution() {
        let segs = square(0.0, 0.0, 9.0, 9.0);
        assert!(
            resolve_winding(&segs, FillRule::NonZero)
                .into_resolved()
                .is_none()
        );
        assert!(
            resolve_winding(&segs, FillRule::EvenOdd)
                .into_resolved()
                .is_none()
        );
    }

    #[test]
    fn overlapping_squares_emit_their_union_boundary() {
        // [0,3]² and [1.5,4.5]², same winding: union 9 + 9 − 1.5² = 15.75.
        let segs = overlapping_squares();
        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("overlap present");
        // One merged edge per boundary line: x=0, x=3, x=1.5, x=4.5.
        assert_eq!(resolved.len(), 4, "merged edges: {resolved:?}");
        assert!(
            (area(&resolved).abs() - 15.75).abs() < 1e-3,
            "union area {}",
            area(&resolved)
        );
        // The overlap's interior boundary edges cancel: between x=1.5
        // and x=3 the two squares' shared edges are inside the union and
        // must not appear.
        assert!(
            resolved
                .iter()
                .all(|e| e.0 >= 0.0 && e.1 >= 0.0 && e.2 >= 0.0 && e.3 >= 0.0),
            "edges outside input bounds: {resolved:?}"
        );
    }

    #[test]
    fn stacked_rectangles_emit_one_edge_per_side() {
        // 40 rectangles [0,10]×[0.5i, 0.5i+5], all same winding: many
        // bands and heavy overlap, but the union is one rectangle
        // [0,10]×[0,24.5] — two merged boundary edges, area 245.
        let segs = stacked_rectangles();
        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("overlap present");
        assert_eq!(resolved.len(), 2, "merged edges: {resolved:?}");
        assert!(
            (area(&resolved).abs() - 245.0).abs() < 1e-3,
            "union area {}",
            area(&resolved)
        );
    }

    #[test]
    fn a_collinear_join_survives_slope_window_cancellation() {
        // The left slopes are about -1e-25 and 1e-9. Their rounded
        // difference equals EPS, although the former lies below
        // `1e-9 - EPS`. The small inner rectangle establishes overlap.
        let segs = collinear_join();
        assert_eq!(
            resolve_winding(&segs, FillRule::NonZero)
                .into_resolved()
                .expect("inner overlap"),
            [(0.0, 0.0, 1.0, 2e9), (10.0, 2e9, 10.0, 0.0)],
        );
    }

    #[test]
    fn a_bow_tie_keeps_both_lobes() {
        // Self-crossing quad: mixed-sign windings cancel in the raw
        // accumulator; resolved coverage is the two-triangle union,
        // area 8.0.
        let segs = bow_tie();
        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("mixed signs overlap");
        assert!(
            (area(&resolved).abs() - 8.0).abs() < 1e-3,
            "lobes area {}",
            area(&resolved).abs()
        );
    }

    #[test]
    fn even_odd_nested_squares_open_the_hole() {
        let segs = nested_squares();
        let resolved = resolve_winding(&segs, FillRule::EvenOdd)
            .into_resolved()
            .expect("winding reaches 2");
        // Outer minus inner area: the hole's boundary edges run
        // reversed (the inner square's winding is cancelled).
        assert!(
            (area(&resolved).abs() - 12.0).abs() < 1e-3,
            "ring area {}",
            area(&resolved).abs()
        );
        assert!(
            resolved
                .iter()
                .any(|&(x0, y0, x1, y1)| { x0 >= 1.0 && x1 >= 1.0 && y1 < y0 && (y0 - y1) > 1.0 }),
            "no upward inner edge emitted for the hole: {resolved:?}"
        );
    }

    /// Whether the open interiors of two segments intersect.
    fn edges_cross(e: (f32, f32, f32, f32), f: (f32, f32, f32, f32)) -> bool {
        let cross = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
            (q.1 - p.1).mul_add(-(r.0 - p.0), (q.0 - p.0) * (r.1 - p.1))
        };
        let (e0, e1, f0, f1) = (
            (f64::from(e.0), f64::from(e.1)),
            (f64::from(e.2), f64::from(e.3)),
            (f64::from(f.0), f64::from(f.1)),
            (f64::from(f.2), f64::from(f.3)),
        );
        let (d1, d2, d3, d4) = (
            cross(f0, f1, e0),
            cross(f0, f1, e1),
            cross(e0, e1, f0),
            cross(e0, e1, f1),
        );
        ((d1 > 0.0) != (d2 > 0.0)) && ((d3 > 0.0) != (d4 > 0.0)) && d1 != 0.0 && d2 != 0.0
    }

    #[test]
    fn a_later_crossing_still_splits_the_band() {
        // The first inverted pair (0,0)-(4,4) vs (1e-10,0)-(-4,4) crosses
        // at y≈5e-11 — on the band's top boundary, a tie, no valid split.
        // A scan that stops at that pair would walk (5,0)-(4,4) and
        // (6,0)-(3,4) while they cross inside at y=2.
        let segs = later_crossing();
        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("crossing present");
        // The crossing splits the band, so no two emitted edges cross
        // strictly inside (the pre-fix walk emitted crossing pieces).
        for (i, first) in resolved.iter().enumerate() {
            for second in &resolved[i + 1..] {
                assert!(
                    !edges_cross(*first, *second),
                    "emitted edges cross: {first:?} x {second:?}"
                );
            }
        }
    }

    #[test]
    fn a_nonadjacent_crossing_still_splits_the_band() {
        // Real geometry from a stroked glyph: at the band top the sweep
        // order is A(+1) B(−1) C(−1) with B just left of C, so the only
        // *adjacent* inversion is B×C — which crossed exactly at the
        // band's top boundary and yields no valid split. C also crosses
        // A inside the band at y≈42.72, non-adjacently; an adjacent-only
        // scan misses it and emits edges that cross inside the band.
        // Verbatim segments from a stroked glyph (the +1 edge, the two
        // diagonals, and the long contour edge sharing its top vertex).
        let segs = nonadjacent_crossing();
        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("crossing present");
        assert!(
            resolved
                .iter()
                .any(|e| (e.1 - 42.7206).abs() < 1e-3 || (e.3 - 42.7206).abs() < 1e-3),
            "no edge boundary at the y≈42.72 crossing: {resolved:?}"
        );
    }

    /// `proves_disjoint` is the pre-sweep proof `resolve_winding` gates
    /// on: over every fixture above it answers `true` exactly when
    /// `resolve_winding` reports [`Winding::Disjoint`] — the sweep
    /// skipped — under either fill rule. The expected column pins the
    /// direction: only the single square is provable; every fixture the
    /// sweep rewrites must be left to it.
    #[test]
    fn proves_disjoint_is_the_pre_sweep_decision() {
        let fixtures = [
            ("a single square", square(0.0, 0.0, 9.0, 9.0), true),
            ("overlapping squares", overlapping_squares(), false),
            ("stacked rectangles", stacked_rectangles(), false),
            ("a collinear join", collinear_join(), false),
            ("a bow tie", bow_tie(), false),
            ("nested squares", nested_squares(), false),
            ("a later crossing", later_crossing(), false),
            ("a nonadjacent crossing", nonadjacent_crossing(), false),
        ];
        for (name, segs, expected) in fixtures {
            assert_eq!(proves_disjoint(&segs), expected, "{name}");
            for rule in [FillRule::NonZero, FillRule::EvenOdd] {
                assert_eq!(
                    proves_disjoint(&segs),
                    resolve_winding(&segs, rule) == Winding::Disjoint,
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn chunk_split_after_late_mark_moved_keeps_join_positions_valid() {
        // 64 active rectangles fill one chunk to capacity (`2 * CHUNK == 128`).
        // The first two overlap (`[0, 3]` and `[1, 4]`) so the sweep runs and
        // live boundary runs populate both halves; the rightmost rectangle also
        // continues across `y = 10` so `JoinIndex` must track its moved chunk.
        let mut segs = square(0.0, 0.0, 3.0, 10.0);
        segs.extend(square(1.0, 0.0, 4.0, 10.0));
        for i in 2..63u16 {
            let x = f32::from(i) * 4.0;
            segs.extend(square(x, 0.0, x + 2.0, 10.0));
        }
        let last_x = 63.0 * 4.0;
        segs.extend(square(last_x, 0.0, last_x + 2.0, 10.0));
        // Collinear continuation for the rightmost rectangle across `y = 10`,
        // plus an insertion at `y = 5` past offset `CHUNK` that splits the
        // full chunk after `mark_moved` recorded `moved_start >= CHUNK`.
        segs.extend(square(last_x, 10.0, last_x + 2.0, 15.0));
        segs.extend(square(last_x + 10.0, 5.0, last_x + 12.0, 10.0));

        let resolved = resolve_winding(&segs, FillRule::NonZero)
            .into_resolved()
            .expect("initial rectangles overlap");
        // Union area: `[0, 4] x [0, 10]` (40) + 61 `[x, x+2] x [0, 10]` (61*20)
        // + `[last_x, last_x+2] x [0, 15]` (30) + `[last_x+10, last_x+12] x [5, 10]` (10).
        let expected_area = 1300.0;
        assert!(
            (area(&resolved).abs() - expected_area).abs() < 1e-3,
            "union area {} != {expected_area}",
            area(&resolved).abs()
        );
        // The moved rightmost rectangle's left and right edges merge across
        // `y = 10` into full `[0, 15]` segments via `JoinIndex`.
        assert!(
            resolved.iter().any(|&(x0, y0, x1, y1)| {
                (x0 - last_x).abs() < 1e-5 && (x1 - last_x).abs() < 1e-5 && (y0 - y1).abs() > 14.0
            }),
            "moved tail edge did not join across y = 10: {resolved:?}"
        );
    }
}

#[cfg(test)]
mod content_tests {
    use kurbo::{Affine, Rect};

    use super::{Command, Compiler, Content, Operation, TextLayouts, append, append_with};
    use crate::shape::ShapeData;
    use crate::{Draw, Group};

    struct TestOp;

    impl Operation for TestOp {
        fn end_mut(&mut self) -> Option<&mut u32> {
            None
        }

        fn same_structure(&self, _other: &Self) -> bool {
            true
        }
    }

    /// A compiler that keeps each drawn command's fill rectangle and the
    /// ambient transform it was drawn under.
    struct Collect;

    impl Compiler for Collect {
        type Op = (Affine, Rect);
        type Error = ();

        fn draw(
            &mut self,
            command: &Command,
            ambient: Affine,
            ops: &mut Vec<Self::Op>,
        ) -> Result<(), ()> {
            let Command::Fill {
                shape: ShapeData::Rect(rect),
                ..
            } = command
            else {
                panic!("unexpected command {command:?}")
            };
            ops.push((ambient, *rect));
            Ok(())
        }

        fn clip(&mut self, _: &ShapeData, _: Affine) -> Result<Self::Op, ()> {
            unreachable!("no clips")
        }

        fn group(&mut self, _: &Group, _: bool) -> Result<Option<Self::Op>, ()> {
            unreachable!("no groups")
        }

        fn end(&mut self) -> Self::Op {
            unreachable!("no scopes")
        }
    }

    impl Operation for (Affine, Rect) {
        fn end_mut(&mut self) -> Option<&mut u32> {
            None
        }

        fn same_structure(&self, _: &Self) -> bool {
            true
        }
    }

    #[test]
    fn a_text_command_lowers_as_its_expansion_under_its_transform() {
        use crate::text::{TextCommand, TextLayoutData};
        use crate::{Draw as _, Fixed, TextLayoutId, WorkingColor};

        let id = TextLayoutId::new(5);
        let rect = Rect::new(1., 2., 3., 4.);
        let mut layouts = TextLayouts::default();
        layouts.add(
            id,
            TextLayoutData::new(
                vec![TextCommand::Fill(rect, WorkingColor::WHITE.into())],
                None,
                &[],
            ),
        );
        let list = crate::Picture::record(|c| {
            c.transform(Fixed(Affine::translate((10., 20.))), |c| {
                c.text(id, Fixed(Affine::scale(2.)));
            });
        });
        let mut ops = Vec::new();
        append_with(
            list.display_list(),
            Affine::IDENTITY,
            &mut Collect,
            &layouts,
            &mut ops,
        )
        .expect("lowers");
        assert_eq!(
            ops,
            [(Affine::translate((10., 20.)) * Affine::scale(2.), rect)]
        );
    }

    #[test]
    #[should_panic(expected = "not registered")]
    fn a_text_command_naming_an_unregistered_layout_panics() {
        use crate::{Draw as _, Fixed, TextLayoutId};

        let list = crate::Picture::record(|c| {
            c.text(TextLayoutId::new(8), Fixed(Affine::IDENTITY));
        });
        let _ = append(
            list.display_list(),
            Affine::IDENTITY,
            &mut Collect,
            &mut Vec::new(),
        );
    }

    #[test]
    fn replacement_returns_the_previous_picture() {
        let previous = crate::Picture::from_list(crate::DisplayList::default());
        let replacement = crate::Picture::record(|c| {
            c.fill(
                crate::kurbo::Rect::new(0., 0., 1., 1.),
                crate::WorkingColor::WHITE,
            );
        });
        let mut content = Content::<TestOp, ()>::new(previous.clone());

        assert_eq!(content.replace(replacement.clone()), (previous, true));
        assert_eq!(
            content.replace(replacement.clone()),
            (replacement.clone(), false)
        );
        assert_eq!(content.into_picture(), replacement);
    }

    fn immutable() -> Content<TestOp, ()> {
        Content::picture(crate::Picture::record(|c| {
            c.fill(
                crate::kurbo::Rect::new(0., 0., 1., 1.),
                crate::WorkingColor::WHITE,
            );
        }))
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "a structural edit targets immutable picture content")
    )]
    fn an_edit_of_immutable_content_is_dropped() {
        let mut content = immutable();
        let before = content.list.clone();
        content.edit(crate::Edit::default());
        assert!(!content.rebuild, "the dropped edit forces no rebuild");
        assert_eq!(content.list, before);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "slot update targets immutable picture content")
    )]
    fn slot_updates_of_immutable_content_are_dropped() {
        let mut content = immutable();
        content.update(Vec::new());
        assert!(
            content.dirty.is_empty(),
            "the dropped updates dirty nothing"
        );
    }

    #[derive(Debug, PartialEq)]
    enum PictureTestOp {
        BeginPicture { local: Affine, end: u32 },
        Draw { ambient: Affine, rect: Rect },
        End,
    }

    impl Operation for PictureTestOp {
        fn end_mut(&mut self) -> Option<&mut u32> {
            match self {
                Self::BeginPicture { end, .. } => Some(end),
                Self::Draw { .. } | Self::End => None,
            }
        }

        fn same_structure(&self, other: &Self) -> bool {
            matches!(
                (self, other),
                (Self::BeginPicture { .. }, Self::BeginPicture { .. })
                    | (Self::Draw { .. }, Self::Draw { .. })
                    | (Self::End, Self::End)
            )
        }

        fn update_picture_transform(&mut self, _: &crate::Picture, local: Affine) -> bool {
            match self {
                Self::BeginPicture { local: stored, .. } => {
                    *stored = local;
                    true
                }
                Self::Draw { .. } | Self::End => false,
            }
        }
    }

    struct PictureTestCompiler {
        draws: usize,
    }

    impl Compiler for PictureTestCompiler {
        type Op = PictureTestOp;
        type Error = ();

        fn draw(
            &mut self,
            command: &Command,
            ambient: Affine,
            ops: &mut Vec<Self::Op>,
        ) -> Result<(), ()> {
            let Command::Fill {
                shape: ShapeData::Rect(rect),
                ..
            } = command
            else {
                panic!("unexpected command {command:?}");
            };
            self.draws += 1;
            ops.push(PictureTestOp::Draw {
                ambient,
                rect: *rect,
            });
            Ok(())
        }

        fn clip(&mut self, _: &ShapeData, _: Affine) -> Result<Self::Op, ()> {
            unreachable!("no clips")
        }

        fn group(&mut self, _: &Group, _: bool) -> Result<Option<Self::Op>, ()> {
            unreachable!("no groups")
        }

        fn picture(&mut self, _: &crate::Picture, local: Affine) -> Result<Option<Self::Op>, ()> {
            Ok(Some(PictureTestOp::BeginPicture { local, end: 0 }))
        }

        fn end(&mut self) -> Self::Op {
            PictureTestOp::End
        }
    }

    #[test]
    fn picture_transform_slot_update_patches_opener_in_place_without_recompiling_body() {
        use crate::{Draw as _, Fixed, Operand, SlotUpdate, WorkingColor};

        let tile = crate::Picture::record(|c| {
            c.fill(Rect::new(0., 0., 16., 16.), WorkingColor::WHITE);
            c.fill(Rect::new(4., 4., 12., 12.), WorkingColor::WHITE);
        });
        let initial = Affine::translate((10., 20.));
        let moved = Affine::translate((13., 25.));
        let list = crate::Picture::record(|c| {
            c.picture(&tile, Fixed(initial));
        });
        let mut content = Content::<PictureTestOp, ()>::new(list);
        let mut compiler = PictureTestCompiler { draws: 0 };
        let layouts = TextLayouts::default();

        content
            .prepare(&mut compiler, &layouts)
            .expect("initial prepare");
        assert_eq!(compiler.draws, 2, "initial compile lowers tile body once");
        let (ops, emissions) = content.prepared();
        assert_eq!(
            ops,
            [
                PictureTestOp::BeginPicture {
                    local: initial,
                    end: 3
                },
                PictureTestOp::Draw {
                    ambient: Affine::IDENTITY,
                    rect: Rect::new(0., 0., 16., 16.),
                },
                PictureTestOp::Draw {
                    ambient: Affine::IDENTITY,
                    rect: Rect::new(4., 4., 12., 12.),
                },
                PictureTestOp::End,
            ]
        );
        for emission in emissions.iter_mut() {
            emission.valid = true;
        }

        content.update(vec![SlotUpdate {
            command: 0,
            value: Operand::Transform(moved),
        }]);
        content
            .prepare(&mut compiler, &layouts)
            .expect("patched prepare");
        assert_eq!(
            compiler.draws, 2,
            "transform-only picture slot update must not recompile inner ops"
        );
        let (ops, emissions) = content.prepared();
        assert_eq!(
            ops[0],
            PictureTestOp::BeginPicture {
                local: moved,
                end: 3
            }
        );
        assert!(!emissions[0].valid, "opener realization invalidated");
        assert!(emissions[1].valid, "inner draw 1 preserved");
        assert!(emissions[2].valid, "inner draw 2 preserved");
        assert!(emissions[3].valid, "closer preserved");
    }
}
