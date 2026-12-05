//! Command footprints survive source replacement and geometry-cache retirement.
//! Only submission promotes prepared footprints to the previous-frame baseline.

use std::{
    hash::{Hash, Hasher},
    ops::Range,
};

use cherenkov::{
    LayerId,
    damage::Region,
    kurbo::{Affine, Rect},
};
use rustc_hash::{FxHashMap, FxHasher};

use super::{
    instance::{FLAG_HAS_CLIP, Instance, KIND_REGION},
    lower::{DrawRange, Frame, Target},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub root: Target,
    pub layer: LayerId,
    pub op: usize,
}

/// Consecutive leaves occupy one contiguous instance span; scope-generated
/// instances lie between sources, never between commands of one source.
pub struct CommandSource {
    pub commands: Range<usize>,
    pub instances: Range<usize>,
    pub first_op: usize,
    pub root: Target,
    pub layer: LayerId,
    pub mask_epoch: Option<u64>,
}

pub struct Command {
    /// Starts at the source start or the preceding command end.
    pub instances_end: usize,
    pub revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Footprint {
    order: usize,
    bounds: [u32; 4],
    signature: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    key: Key,
    pass: usize,
    footprint: Footprint,
}

#[derive(Default)]
pub struct Commands {
    previous: Vec<Entry>,
    prepared: Vec<Entry>,
    previous_map: FxHashMap<(Key, usize), usize>,
    prepared_map: FxHashMap<(Key, usize), usize>,
    matched: Vec<bool>,
    pass_full: Vec<bool>,
    previous_targets: Vec<Target>,
    previous_states: Vec<Option<u64>>,
    states: Vec<Option<u64>>,
    targets: Vec<Target>,
    spans: Vec<(Range<usize>, usize, u64)>,
    regions: Vec<Region>,
    last_order: Vec<usize>,
    pending: bool,
    correspondence: Correspondence,
}

/// Pass indices are frame-local. Independent single-write attachments retain
/// their history when unrelated realizations enter or leave the frame.
#[derive(Default)]
struct Correspondence {
    stable: bool,
    before: Vec<Option<usize>>,
    after: Vec<Option<usize>>,
    targets: FxHashMap<Target, (Option<usize>, Option<usize>)>,
}

impl Correspondence {
    fn prepare(&mut self, frame: &Frame, previous: &[Target], current: &[Target]) {
        self.stable = previous == current;
        if self.stable {
            return;
        }
        self.before.clear();
        self.before.resize(current.len(), None);
        self.after.clear();
        self.after.resize(previous.len(), None);
        self.targets.clear();
        for (index, target) in previous.iter().enumerate() {
            self.targets
                .entry(*target)
                .and_modify(|indices| indices.0 = None)
                .or_insert((Some(index), None));
        }
        for (index, target) in current.iter().enumerate() {
            let Some((before, after)) = self.targets.get_mut(target) else {
                continue;
            };
            if after.is_some() {
                // Multiple writes depend on their relative position among
                // captures and composites. They need a new dependency walk.
                *before = None;
            }
            *after = Some(index);
        }
        for &(before, after) in self.targets.values() {
            let (Some(before), Some(after)) = (before, after) else {
                continue;
            };
            let pass = &frame.passes[after];
            if matches!(
                pass.target,
                Target::Part(_) | Target::Plane(_) | Target::Projected(_)
            ) && pass.clear.is_some()
                && pass.capture.is_none()
                && pass.backdrop_copy.is_none()
                && pass.ranges.iter().all(|range| range.source.is_none())
            {
                self.before[after] = Some(before);
                self.after[before] = Some(after);
            }
        }
    }

    fn before(&self, index: usize) -> Option<usize> {
        if self.stable {
            Some(index)
        } else {
            self.before[index]
        }
    }

    fn after(&self, index: usize) -> Option<usize> {
        if self.stable {
            Some(index)
        } else {
            self.after[index]
        }
    }

    fn bytes(&self) -> usize {
        (self.before.capacity() + self.after.capacity()) * size_of::<Option<usize>>()
            + self.targets.capacity() * size_of::<(Target, (Option<usize>, Option<usize>))>()
    }
}

impl Commands {
    pub fn forget(&mut self) {
        self.previous.clear();
        self.previous_targets.clear();
        self.previous_states.clear();
        self.pending = false;
    }

    /// Replacement storage has no retained pixels, including its clear color.
    /// Keep other attachments' submitted footprints and preserve this invalidation
    /// across preparations that never reach submission.
    pub fn forget_target(&mut self, target: Target) {
        for (previous, state) in self.previous_targets.iter().zip(&mut self.previous_states) {
            if *previous == target {
                *state = None;
            }
        }
    }

    pub fn bytes(&self) -> u64 {
        ((self.previous.capacity() + self.prepared.capacity()) * size_of::<Entry>()
            + (self.previous_map.capacity() + self.prepared_map.capacity())
                * size_of::<((Key, usize), usize)>()
            + self.matched.capacity() * size_of::<bool>()
            + self.pass_full.capacity() * size_of::<bool>()
            + (self.previous_targets.capacity() + self.targets.capacity()) * size_of::<Target>()
            + (self.previous_states.capacity() + self.states.capacity()) * size_of::<Option<u64>>()
            + self.spans.capacity() * size_of::<(Range<usize>, usize, u64)>()
            + self.regions.capacity() * size_of::<Region>()
            + self.last_order.capacity() * size_of::<usize>()
            + self.correspondence.bytes()) as u64
            + self
                .regions
                .iter()
                .map(|region| region.heap_bytes().0)
                .sum::<u64>()
    }

    pub fn pass(&self, index: usize) -> &Region {
        &self.regions[index]
    }

    pub fn pixels(&self) -> u64 {
        self.regions.iter().map(Region::pixel_area).sum()
    }

    #[cfg(test)]
    pub fn update(&mut self, frame: &Frame) {
        self.update_resources(frame, |_| 0);
    }

    pub fn update_resources(&mut self, frame: &Frame, version: impl Fn(&DrawRange) -> u64) {
        self.begin(frame, &version);
        for (index, now) in self.states.iter().enumerate() {
            let before = self
                .correspondence
                .before(index)
                .and_then(|old| self.previous_states[old]);
            if before != *now {
                add(&mut self.regions[index], frame.passes[index].region);
            }
        }
        self.pass_full.clear();
        self.pass_full.extend(
            self.regions
                .iter()
                .zip(&frame.passes)
                .map(|(region, pass)| region_covers(region, pass.region)),
        );
        self.collect_and_diff(frame);
    }

    fn begin(&mut self, frame: &Frame, version: &impl Fn(&DrawRange) -> u64) {
        self.pending = true;
        self.prepared.clear();
        self.previous_map.clear();
        self.prepared_map.clear();
        self.last_order.clear();
        self.last_order.resize(frame.passes.len(), 0);
        self.targets.clear();
        self.targets
            .extend(frame.passes.iter().map(|pass| pass.target));
        self.correspondence
            .prepare(frame, &self.previous_targets, &self.targets);
        self.states.clear();
        self.states
            .extend((0..frame.passes.len()).map(|index| Some(pass_state(frame, index, version))));
        self.spans.clear();
        for (pass, data) in frame.passes.iter().enumerate() {
            self.spans.extend(data.ranges.iter().map(|range| {
                (
                    range.instances.start as usize..range.instances.end as usize,
                    pass,
                    range_state(range, version(range)),
                )
            }));
        }
        self.spans.sort_unstable_by_key(|(span, _, _)| span.start);
        self.regions.truncate(frame.passes.len());
        for (index, pass) in frame.passes.iter().enumerate() {
            let [x, y, width, height] = pass.region;
            let extent = (x + width, y + height);
            if let Some(region) = self.regions.get_mut(index) {
                if region.extent() == extent {
                    region.clear();
                } else {
                    *region = Region::new(extent);
                }
            } else {
                self.regions.push(Region::new(extent));
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "streaming aligned fast path with exact lazy-map fallback for structural edits"
    )]
    fn collect_and_diff(&mut self, frame: &Frame) {
        let mut prev_cursor = 0_usize;
        let mut aligned = true;
        for source in &frame.command_sources {
            let mut first_instance = source.instances.start;
            let mut span_cursor = self
                .spans
                .partition_point(|(span, _, _)| span.end <= first_instance);
            for (offset, command) in frame.commands[source.commands.clone()].iter().enumerate() {
                let command_instances = first_instance..command.instances_end;
                first_instance = command.instances_end;
                if command_instances.is_empty() {
                    continue;
                }
                let order = source.commands.start + offset;
                let key = Key {
                    root: source.root,
                    layer: source.layer,
                    op: source.first_op + offset,
                };
                while span_cursor < self.spans.len()
                    && self.spans[span_cursor].0.end <= command_instances.start
                {
                    span_cursor += 1;
                }
                let mut span_idx = span_cursor;
                while span_idx < self.spans.len()
                    && self.spans[span_idx].0.start < command_instances.end
                {
                    let (ref span, pass, binding) = self.spans[span_idx];
                    let start = span.start.max(command_instances.start);
                    let end = span.end.min(command_instances.end);
                    span_idx += 1;
                    if start >= end {
                        continue;
                    }
                    let instances = &frame.instances[start..end];
                    let extent = self.regions[pass].extent();
                    let mut footprint = Footprint {
                        order,
                        bounds: super::lower::union_region(
                            instances
                                .iter()
                                .map(clipped_bounds)
                                .filter(|bounds| bounds[0] < bounds[2] && bounds[1] < bounds[3]),
                            extent.0,
                            extent.1,
                        ),
                        signature: signature(command, source, &instances[0], binding),
                    };
                    // Fold any adjacent spans for the same `(key, pass)` right
                    // here so split-range leaves still match `previous` linearly.
                    while span_idx < self.spans.len()
                        && self.spans[span_idx].0.start < command_instances.end
                        && self.spans[span_idx].1 == pass
                    {
                        let (ref next_span, _, next_binding) = self.spans[span_idx];
                        let nstart = next_span.start.max(command_instances.start);
                        let nend = next_span.end.min(command_instances.end);
                        span_idx += 1;
                        if nstart >= nend {
                            continue;
                        }
                        let ninst = &frame.instances[nstart..nend];
                        let nbounds = super::lower::union_region(
                            ninst
                                .iter()
                                .map(clipped_bounds)
                                .filter(|bounds| bounds[0] < bounds[2] && bounds[1] < bounds[3]),
                            extent.0,
                            extent.1,
                        );
                        let nsig = signature(command, source, &ninst[0], next_binding);
                        footprint.bounds = cover(footprint.bounds, nbounds);
                        footprint.signature = footprint.signature.rotate_left(7) ^ nsig;
                    }
                    if aligned {
                        let expected_before = self.correspondence.before(pass);
                        if let Some(prev) = self.previous.get(prev_cursor)
                            && expected_before == Some(prev.pass)
                            && prev.key == key
                        {
                            let before = prev.footprint;
                            if before.order + 1 < self.last_order[pass] {
                                self.regions[pass].mark_full();
                                self.pass_full[pass] = true;
                            }
                            self.last_order[pass] = self.last_order[pass].max(before.order + 1);
                            if !self.pass_full[pass]
                                && (before.bounds != footprint.bounds
                                    || before.signature != footprint.signature)
                            {
                                add(&mut self.regions[pass], footprint.bounds);
                                add(&mut self.regions[pass], before.bounds);
                                if region_covers(&self.regions[pass], frame.passes[pass].region) {
                                    self.pass_full[pass] = true;
                                }
                            }
                            self.prepared.push(Entry {
                                key,
                                pass,
                                footprint,
                            });
                            prev_cursor += 1;
                            continue;
                        }
                        // Structural edit, insertion, deletion, or first frame:
                        // materialize the lookup tables lazily from the entries
                        // already processed and finish with exact general diffing.
                        aligned = false;
                        self.previous_map.reserve(self.previous.len());
                        for (i, entry) in self.previous.iter().enumerate() {
                            self.previous_map.insert((entry.key, entry.pass), i);
                        }
                        self.prepared_map.reserve(self.prepared.len() + 16);
                        for (i, entry) in self.prepared.iter().enumerate() {
                            self.prepared_map.insert((entry.key, entry.pass), i);
                        }
                        self.matched.clear();
                        self.matched.resize(self.previous.len(), false);
                        for slot in &mut self.matched[..prev_cursor] {
                            *slot = true;
                        }
                    }
                    if let Some(&prev_idx) = self
                        .correspondence
                        .before(pass)
                        .and_then(|old_pass| self.previous_map.get(&(key, old_pass)))
                    {
                        let before = self.previous[prev_idx].footprint;
                        if before.order + 1 < self.last_order[pass] {
                            self.regions[pass].mark_full();
                            self.pass_full[pass] = true;
                        }
                        self.last_order[pass] = self.last_order[pass].max(before.order + 1);
                    }
                    if let Some(&idx) = self.prepared_map.get(&(key, pass)) {
                        let old = &mut self.prepared[idx].footprint;
                        old.bounds = cover(old.bounds, footprint.bounds);
                        old.signature = old.signature.rotate_left(7) ^ footprint.signature;
                    } else {
                        let idx = self.prepared.len();
                        self.prepared.push(Entry {
                            key,
                            pass,
                            footprint,
                        });
                        self.prepared_map.insert((key, pass), idx);
                    }
                }
            }
        }
        if aligned {
            // Any trailing entries in `previous` were removed this frame.
            for prev in &self.previous[prev_cursor..] {
                if let Some(index) = self.correspondence.after(prev.pass)
                    && !self.pass_full[index]
                {
                    add(&mut self.regions[index], prev.footprint.bounds);
                    if region_covers(&self.regions[index], frame.passes[index].region) {
                        self.pass_full[index] = true;
                    }
                }
            }
            return;
        }
        // General fallback diff for entries after divergence (and any folded
        // earlier entries whose key reappeared later in the frame).
        for entry in &self.prepared {
            let pass = entry.pass;
            let prev_idx = self
                .correspondence
                .before(pass)
                .and_then(|old_pass| self.previous_map.get(&(entry.key, old_pass)).copied());
            if let Some(idx) = prev_idx {
                self.matched[idx] = true;
            }
            if self.pass_full[pass] {
                continue;
            }
            let before = prev_idx.map(|idx| self.previous[idx].footprint);
            if before.is_none_or(|old| {
                old.bounds != entry.footprint.bounds || old.signature != entry.footprint.signature
            }) {
                add(&mut self.regions[pass], entry.footprint.bounds);
                if let Some(before) = before {
                    add(&mut self.regions[pass], before.bounds);
                }
                if region_covers(&self.regions[pass], frame.passes[pass].region) {
                    self.pass_full[pass] = true;
                }
            }
        }
        for (i, prev) in self.previous.iter().enumerate() {
            if !self.matched[i]
                && let Some(index) = self.correspondence.after(prev.pass)
                && !self.pass_full[index]
            {
                add(&mut self.regions[index], prev.footprint.bounds);
                if region_covers(&self.regions[index], frame.passes[index].region) {
                    self.pass_full[index] = true;
                }
            }
        }
    }

    pub fn invalidate_pass(&mut self, frame: &Frame, index: usize) {
        add(&mut self.regions[index], frame.passes[index].region);
    }

    pub fn invalidate_range(&mut self, frame: &Frame, index: usize, range: &DrawRange) {
        let extent = self.regions[index].extent();
        let bounds = super::lower::union_region(
            frame.instances[range.instances.start as usize..range.instances.end as usize]
                .iter()
                .map(clipped_bounds),
            extent.0,
            extent.1,
        );
        add(&mut self.regions[index], bounds);
    }

    pub fn submitted(&mut self) {
        if !std::mem::take(&mut self.pending) {
            return;
        }
        std::mem::swap(&mut self.previous, &mut self.prepared);
        std::mem::swap(&mut self.previous_targets, &mut self.targets);
        std::mem::swap(&mut self.previous_states, &mut self.states);
    }
}

/// State not owned by a leaf emission: attachment operations and synthetic
/// composites. Instance buffer offsets are not semantic state.
fn pass_state(frame: &Frame, index: usize, version: &impl Fn(&DrawRange) -> u64) -> u64 {
    let pass = &frame.passes[index];
    let mut hash = FxHasher::default();
    pass.clear
        .map(|color| color.map(f32::to_bits))
        .hash(&mut hash);
    pass.region.hash(&mut hash);
    (pass.space == cherenkov::BlendSpace::Linear).hash(&mut hash);
    pass.backdrop_copy.hash(&mut hash);
    pass.capture
        .map(|capture| {
            (
                capture.group,
                capture.region,
                capture.copy_from,
                capture.levels,
                capture.resolve.map(|resolve| {
                    (
                        resolve.scale.to_bits(),
                        resolve.space == cherenkov::BlendSpace::Linear,
                        resolve.device,
                        resolve.extent,
                    )
                }),
            )
        })
        .hash(&mut hash);
    for (_, key) in frame.filters.iter().filter(|(owner, _)| *owner == index) {
        key.hash(&mut hash);
    }
    for (_, transform) in frame
        .filter_transforms
        .iter()
        .filter(|(owner, _)| *owner == index)
    {
        transform.as_coeffs().map(f64::to_bits).hash(&mut hash);
    }
    frame.filter_output_size(index).hash(&mut hash);
    for (_, parameters) in frame.shadows.iter().filter(|(owner, _)| *owner == index) {
        parameters
            .transform
            .as_coeffs()
            .map(f64::to_bits)
            .hash(&mut hash);
        parameters.sigma.to_bits().hash(&mut hash);
        parameters.spread.to_bits().hash(&mut hash);
    }
    for (_, levels) in frame.reduces.iter().filter(|(owner, _)| *owner == index) {
        levels.hash(&mut hash);
    }
    for range in &pass.ranges {
        let mut cursor = range.instances.start as usize;
        let end = range.instances.end as usize;
        let first = frame
            .command_sources
            .partition_point(|command| command.instances.end <= cursor);
        for command in frame.command_sources[first..]
            .iter()
            .take_while(|command| command.instances.start < end)
        {
            let synthetic_end = command.instances.start.min(end);
            if cursor < synthetic_end {
                range_state(range, version(range)).hash(&mut hash);
                synthetic_state(frame, cursor..synthetic_end, &mut hash);
            }
            cursor = cursor.max(command.instances.end).min(end);
        }
        if cursor < end {
            range_state(range, version(range)).hash(&mut hash);
            synthetic_state(frame, cursor..end, &mut hash);
        }
    }
    hash.finish()
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "union headers encode validated bounded integer member counts"
)]
fn synthetic_state(frame: &Frame, instances: Range<usize>, hash: &mut FxHasher) {
    use super::instance::{FLAG_UNION, PAINT_BACKDROP, PAINT_PROJECTIVE};
    for instance in &frame.instances[instances] {
        let mut template = *instance;
        let count = match instance.meta[1] {
            PAINT_BACKDROP => ((instance.meta[3] >> 8) & 0xff) as usize,
            PAINT_PROJECTIVE => 3,
            _ => 0,
        };
        if count != 0 {
            let first = instance.meta[2] as usize;
            hash.write(bytemuck::cast_slice(&frame.stops[first..first + count]));
            template.meta[2] = 0;
        }
        if instance.meta[3] & (FLAG_UNION << 24) != 0 {
            let first = instance.uv[0].to_bits() as usize;
            let header = frame.stops[first].color;
            let stride = if header[2] == 0.0 { 2 } else { 3 };
            let count = 1 + stride * header[1] as usize;
            hash.write(bytemuck::cast_slice(&frame.stops[first..first + count]));
            template.uv[0] = 0.0;
        }
        hash.write(bytemuck::bytes_of(&template));
    }
}

fn range_state(range: &DrawRange, version: u64) -> u64 {
    let mut hash = FxHasher::default();
    version.hash(&mut hash);
    range.source.hash(&mut hash);
    range.image.hash(&mut hash);
    range.mask.hash(&mut hash);
    range.pipeline.hash(&mut hash);
    range.variant.hash(&mut hash);
    hash.finish()
}

pub(in crate::render) const MAX_SCISSORS: usize = 4;

fn region_covers(region: &Region, bounds: [u32; 4]) -> bool {
    let [x, y, width, height] = bounds;
    if width == 0 || height == 0 {
        return true;
    }
    let x1 = x.saturating_add(width);
    let y1 = y.saturating_add(height);
    region.rectangles().iter().any(|rect| {
        let [rx, ry, rw, rh]: [u32; 4] = rect.xywh().into();
        rx <= x && ry <= y && rx.saturating_add(rw) >= x1 && ry.saturating_add(rh) >= y1
    })
}

/// Preserve up to `MAX_SCISSORS` disjoint damage rectangles so distant local
/// updates skip the clean gap between them without replaying a pass's geometry
/// across an unbounded scissor list on scattered edits.
pub(in crate::render) fn add(region: &mut Region, bounds: [u32; 4]) {
    let [x, y, width, height] = bounds;
    if width == 0 || height == 0 || region_covers(region, bounds) {
        return;
    }
    region.add(x, y, width, height);
    if region.rectangles().len() <= MAX_SCISSORS {
        return;
    }
    let mut boxes = [[0_u32; 4]; 32];
    let rects = region.rectangles();
    let mut len = if rects.len() <= boxes.len() {
        for (slot, rect) in boxes.iter_mut().zip(rects) {
            *slot = rect.xywh().into();
        }
        rects.len()
    } else {
        let mut all = [0_u32; 4];
        for rect in rects {
            all = cover(all, rect.xywh().into());
        }
        boxes[0] = all;
        1
    };
    coalesce_overlapping(&mut boxes, &mut len);
    while len > MAX_SCISSORS {
        let mut best = (0, 1, u64::MAX);
        for i in 0..len {
            for j in (i + 1)..len {
                let joined = cover(boxes[i], boxes[j]);
                let waste =
                    box_area(joined).saturating_sub(box_area(boxes[i]) + box_area(boxes[j]));
                if waste < best.2 {
                    best = (i, j, waste);
                }
            }
        }
        boxes[best.0] = cover(boxes[best.0], boxes[best.1]);
        len -= 1;
        boxes[best.1] = boxes[len];
        coalesce_overlapping(&mut boxes, &mut len);
    }
    region.clear();
    for &[bx, by, bw, bh] in &boxes[..len] {
        region.add(bx, by, bw, bh);
    }
}

const fn box_area(bounds: [u32; 4]) -> u64 {
    bounds[2] as u64 * bounds[3] as u64
}

const fn boxes_overlap(a: [u32; 4], b: [u32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

fn coalesce_overlapping(boxes: &mut [[u32; 4]; 32], len: &mut usize) {
    loop {
        let mut merged = false;
        'pair: for i in 0..*len {
            for j in (i + 1)..*len {
                if boxes_overlap(boxes[i], boxes[j]) {
                    boxes[i] = cover(boxes[i], boxes[j]);
                    *len -= 1;
                    boxes[j] = boxes[*len];
                    merged = true;
                    break 'pair;
                }
            }
        }
        if !merged {
            return;
        }
    }
}

pub(super) fn cover(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    if a[2] == 0 || a[3] == 0 {
        return b;
    }
    if b[2] == 0 || b[3] == 0 {
        return a;
    }
    let x = a[0].min(b[0]);
    let y = a[1].min(b[1]);
    [
        x,
        y,
        (a[0] + a[2]).max(b[0] + b[2]) - x,
        (a[1] + a[3]).max(b[1] + b[3]) - y,
    ]
}

fn signature(command: &Command, source: &CommandSource, instance: &Instance, binding: u64) -> u64 {
    let mut hash = FxHasher::default();
    binding.hash(&mut hash);
    command.revision.hash(&mut hash);
    source.mask_epoch.hash(&mut hash);
    let mut template = *instance;
    // Frame-local gradient offsets are allocation addresses, not paint.
    // Paint and geometry changes advance the retained emission revision.
    if template.meta[0] != KIND_REGION {
        template.meta[2] = 0;
    }
    hash.write(bytemuck::bytes_of(&template));
    hash.finish()
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "GPU bounds are f32; clip math uses f64 before returning to that representation"
)]
pub(super) fn clipped_bounds(instance: &Instance) -> [f32; 4] {
    let bounds = super::lower::device_bbox(instance);
    if instance.meta[3] & (FLAG_HAS_CLIP << 24) == 0 {
        return bounds;
    }
    let [xx, yx, xy, yy, tx, ty, _, _] = instance.clip_inv.map(f64::from);
    let [half_x, half_y] = instance.clip.half.map(f64::from);
    let clip = Affine::new([xx, yx, xy, yy, tx, ty])
        .inverse()
        .transform_rect_bbox(Rect::new(-half_x, -half_y, half_x, half_y));
    [
        bounds[0].max(clip.x0 as f32),
        bounds[1].max(clip.y0 as f32),
        bounds[2].min(clip.x1 as f32),
        bounds[3].min(clip.y1 as f32),
    ]
}

#[cfg(test)]
#[path = "damage_tests.rs"]
mod tests;
