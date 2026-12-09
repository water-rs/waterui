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
    instance::{
        FLAG_HAS_CLIP, FLAG_HAS_INNER, FLAG_HAS_MASK, Instance, KIND_CONVEX, KIND_GLYPH,
        KIND_POLYGON, KIND_REGION, PAINT_SOLID, Shape, Stop, has_grad_stop, read_clip_stops,
        read_grad_stop,
    },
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

/// Sentinel indicating a [`Command`] did not record precomputed device bounds.
pub const UNSET_BOUNDS: [f32; 4] = [f32::INFINITY, 0.0, f32::NEG_INFINITY, 0.0];

pub struct Command {
    /// Starts at the source start or the preceding command end.
    pub instances_end: usize,
    pub revision: u64,
    /// Optional precomputed unclipped device-space bounds `[x0, y0, x1, y1]`
    /// covering all instances emitted by this command. Unset when `bounds[0] > bounds[2]`.
    pub bounds: [f32; 4],
    /// Optional precomputed [`instance_signature`] of the command's first
    /// unclipped instance, allowing damage diffing without reading back from
    /// write-combined GPU memory.
    pub first_sig: Option<std::num::NonZeroU64>,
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
    previous_single_stream: bool,
    prepared_single_stream: bool,
    correspondence: Correspondence,
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    parallel_scratch: Vec<Vec<Entry>>,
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
        self.previous_single_stream = false;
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
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        let scratch_bytes: usize = self
            .parallel_scratch
            .iter()
            .map(|v| v.capacity() * size_of::<Entry>())
            .sum::<usize>()
            + self.parallel_scratch.capacity() * size_of::<Vec<Entry>>();
        #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
        let scratch_bytes = 0usize;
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
            + scratch_bytes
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

    #[inline]
    pub fn pass_is_full(&self, index: usize) -> bool {
        self.pass_full.get(index).copied().unwrap_or(false)
    }

    pub fn pixels(&self) -> u64 {
        self.regions.iter().map(Region::pixel_area).sum()
    }

    #[cfg(test)]
    pub fn update(&mut self, frame: &Frame) {
        self.update_resources_inner(
            frame,
            |_| 0,
            false,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            None,
        );
    }

    #[cfg(any(test, not(all(feature = "parallel", not(target_arch = "wasm32")))))]
    pub fn update_resources(&mut self, frame: &Frame, version: impl Fn(&DrawRange) -> u64) {
        let single_clear = frame.passes.len() == 1 && frame.passes[0].clear.is_some();
        self.update_resources_inner(
            frame,
            version,
            single_clear,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            None,
        );
    }

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    pub fn update_resources_parallel(
        &mut self,
        frame: &Frame,
        preparation: &super::PreparationPool,
        version: impl Fn(&DrawRange) -> u64,
    ) {
        let single_clear = frame.passes.len() == 1 && frame.passes[0].clear.is_some();
        self.update_resources_inner(frame, version, single_clear, Some(preparation));
    }

    fn update_resources_inner(
        &mut self,
        frame: &Frame,
        version: impl Fn(&DrawRange) -> u64,
        single_clear_quarter: bool,
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))] preparation: Option<
            &super::PreparationPool,
        >,
    ) {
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
        self.collect_and_diff(
            frame,
            single_clear_quarter,
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            preparation,
        );
    }

    fn begin(&mut self, frame: &Frame, version: &impl Fn(&DrawRange) -> u64) {
        self.pending = true;
        self.prepared.clear();
        self.prepared.reserve(frame.commands.len());
        if !self.previous_map.is_empty() {
            self.previous_map.clear();
        }
        if !self.prepared_map.is_empty() {
            self.prepared_map.clear();
        }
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
        reason = "streaming aligned/merge-join fast path with exact lazy-map fallback for structural edits"
    )]
    fn collect_and_diff(
        &mut self,
        frame: &Frame,
        single_clear_quarter: bool,
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))] preparation: Option<
            &super::PreparationPool,
        >,
    ) {
        let quarter_area = if single_clear_quarter {
            let r = frame.passes[0].region;
            u64::from(r[2]).saturating_mul(u64::from(r[3]))
        } else {
            0
        };
        let mut dirty_area_ub = 0_u64;
        let rect_area = |r: [u32; 4]| u64::from(r[2]).saturating_mul(u64::from(r[3]));
        let is_full_now = |region: &mut Region, pass_region: [u32; 4], area_ub: u64| -> bool {
            if single_clear_quarter {
                if area_ub.saturating_mul(16) < quarter_area {
                    return false;
                }
                if area_ub >= quarter_area && region_covers(region, pass_region) {
                    return true;
                }
                let area = region.pixel_area();
                if area.saturating_mul(4) >= quarter_area
                    || (region.rectangles().len() >= 4 && area.saturating_mul(16) >= quarter_area)
                {
                    region.mark_full();
                    return true;
                }
                return false;
            }
            region_covers(region, pass_region)
        };
        let unique_sources = sources_are_disjoint(&frame.command_sources);
        let first_frame_unique = self.previous.is_empty() && unique_sources;
        let mut partial_passes = self.pass_full.iter().filter(|&&full| !full).count();
        let mut skip_maps = partial_passes == 0 && unique_sources;
        let mut all_sources_single_pass = unique_sources;

        let mut prev_cursor = 0_usize;
        let mut aligned = true;
        for source_idx in 0..frame.command_sources.len() {
            let source = &frame.command_sources[source_idx];
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if skip_maps && self.spans.len() == 1 && preparation.is_some() {
                let remaining = &frame.command_sources[source_idx..];
                let remaining_cmds: usize = remaining.iter().map(|s| s.commands.len()).sum();
                let (ref span, pass, binding) = self.spans[0];
                if remaining_cmds >= 4096
                    && remaining
                        .iter()
                        .all(|s| s.instances.start >= span.start && s.instances.end <= span.end)
                    && let Some(pool) = preparation.and_then(super::PreparationPool::get)
                    && self.collect_skip_maps_parallel(frame, remaining, pass, binding, pool)
                {
                    break;
                }
            }
            let source_op_end = source.first_op + source.commands.len();
            let mut first_instance = source.instances.start;
            let mut span_cursor = self
                .spans
                .partition_point(|(span, _, _)| span.end <= first_instance);
            let mut src_pass: Option<usize> = None;
            let mut src_single_pass = true;
            for (span, pass, _) in &self.spans[span_cursor..] {
                if span.start >= source.instances.end {
                    break;
                }
                if let Some(p) = src_pass {
                    if p != *pass {
                        src_single_pass = false;
                        break;
                    }
                } else {
                    src_pass = Some(*pass);
                }
            }
            if !src_single_pass {
                all_sources_single_pass = false;
            }
            if skip_maps
                && let Some((span, pass, binding)) = self.spans.get(span_cursor)
                && span.start <= source.instances.start
                && span.end >= source.instances.end
            {
                let pass = *pass;
                let binding = *binding;
                let extent = self.regions[pass].extent();
                for (offset, command) in frame.commands[source.commands.clone()].iter().enumerate()
                {
                    let command_instances = first_instance..command.instances_end;
                    first_instance = command.instances_end;
                    if command_instances.is_empty() {
                        continue;
                    }
                    let (bounds, first_signature) = if let Some(inst_sig) = command.first_sig
                        && command.bounds[0] < command.bounds[2]
                        && command.bounds[1] < command.bounds[3]
                    {
                        (
                            bounds_to_u32_rect(command.bounds, extent.0, extent.1),
                            combine_signature(command, source, inst_sig, binding),
                        )
                    } else {
                        let instances = &frame.instances[command_instances];
                        let bounds = if command.bounds[0] < command.bounds[2]
                            && command.bounds[1] < command.bounds[3]
                            && instances[0].meta[3] & (FLAG_HAS_CLIP << 24) == 0
                        {
                            bounds_to_u32_rect(command.bounds, extent.0, extent.1)
                        } else {
                            super::lower::union_region(
                                instances
                                    .iter()
                                    .map(|inst| clipped_bounds(inst, &frame.stops))
                                    .filter(|bounds| {
                                        bounds[0] < bounds[2] && bounds[1] < bounds[3]
                                    }),
                                extent.0,
                                extent.1,
                            )
                        };
                        (
                            bounds,
                            signature(command, source, &instances[0], &frame.stops, binding),
                        )
                    };
                    self.prepared.push(Entry {
                        key: Key {
                            root: source.root,
                            layer: source.layer,
                            op: source.first_op + offset,
                        },
                        pass,
                        footprint: Footprint {
                            order: source.commands.start + offset,
                            bounds,
                            signature: first_signature,
                        },
                    });
                }
                continue;
            }
            let merge_stream = if aligned
                && !first_frame_unique
                && !skip_maps
                && self.previous_single_stream
                && unique_sources
                && src_single_pass
                && let Some(sp) = src_pass
                && let Some(old_pass) = self.correspondence.before(sp)
                && self.previous.get(prev_cursor).is_some_and(|prev| {
                    prev.pass == old_pass
                        && prev.key.root == source.root
                        && prev.key.layer == source.layer
                        && prev.key.op >= source.first_op
                        && prev.key.op < source_op_end
                }) {
                Some((sp, old_pass))
            } else {
                None
            };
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
                    let extent = self.regions[pass].extent();
                    let (bounds, first_signature) = if let Some(inst_sig) = command.first_sig
                        && start == command_instances.start
                        && end == command_instances.end
                        && command.bounds[0] < command.bounds[2]
                        && command.bounds[1] < command.bounds[3]
                    {
                        (
                            bounds_to_u32_rect(command.bounds, extent.0, extent.1),
                            combine_signature(command, source, inst_sig, binding),
                        )
                    } else {
                        let instances = &frame.instances[start..end];
                        let bounds = if start == command_instances.start
                            && end == command_instances.end
                            && command.bounds[0] < command.bounds[2]
                            && command.bounds[1] < command.bounds[3]
                            && instances[0].meta[3] & (FLAG_HAS_CLIP << 24) == 0
                        {
                            bounds_to_u32_rect(command.bounds, extent.0, extent.1)
                        } else {
                            super::lower::union_region(
                                instances
                                    .iter()
                                    .map(|inst| clipped_bounds(inst, &frame.stops))
                                    .filter(|bounds| {
                                        bounds[0] < bounds[2] && bounds[1] < bounds[3]
                                    }),
                                extent.0,
                                extent.1,
                            )
                        };
                        (
                            bounds,
                            signature(command, source, &instances[0], &frame.stops, binding),
                        )
                    };
                    let mut footprint = Footprint {
                        order,
                        bounds,
                        signature: first_signature,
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
                                .map(|inst| clipped_bounds(inst, &frame.stops))
                                .filter(|bounds| bounds[0] < bounds[2] && bounds[1] < bounds[3]),
                            extent.0,
                            extent.1,
                        );
                        let nsig =
                            signature(command, source, &ninst[0], &frame.stops, next_binding);
                        footprint.bounds = cover(footprint.bounds, nbounds);
                        footprint.signature = footprint.signature.rotate_left(7) ^ nsig;
                    }
                    if skip_maps {
                        self.prepared.push(Entry {
                            key,
                            pass,
                            footprint,
                        });
                        continue;
                    }
                    if aligned {
                        if first_frame_unique {
                            if !self.pass_full[pass] {
                                add(&mut self.regions[pass], footprint.bounds);
                                dirty_area_ub =
                                    dirty_area_ub.saturating_add(rect_area(footprint.bounds));
                                if is_full_now(
                                    &mut self.regions[pass],
                                    frame.passes[pass].region,
                                    dirty_area_ub,
                                ) {
                                    self.pass_full[pass] = true;
                                    partial_passes -= 1;
                                    if partial_passes == 0 && unique_sources {
                                        skip_maps = true;
                                    }
                                }
                            }
                            self.prepared.push(Entry {
                                key,
                                pass,
                                footprint,
                            });
                            continue;
                        }
                        if let Some((_, old_pass)) = merge_stream {
                            while let Some(prev) = self.previous.get(prev_cursor)
                                && prev.pass == old_pass
                                && prev.key.root == source.root
                                && prev.key.layer == source.layer
                                && prev.key.op < key.op
                            {
                                if !self.pass_full[pass] {
                                    add(&mut self.regions[pass], prev.footprint.bounds);
                                    dirty_area_ub = dirty_area_ub
                                        .saturating_add(rect_area(prev.footprint.bounds));
                                    if is_full_now(
                                        &mut self.regions[pass],
                                        frame.passes[pass].region,
                                        dirty_area_ub,
                                    ) {
                                        self.pass_full[pass] = true;
                                        partial_passes -= 1;
                                        if partial_passes == 0 && unique_sources {
                                            skip_maps = true;
                                        }
                                    }
                                }
                                prev_cursor += 1;
                            }
                            if let Some(prev) = self.previous.get(prev_cursor)
                                && prev.pass == old_pass
                                && prev.key.root == source.root
                                && prev.key.layer == source.layer
                                && prev.key.op == key.op
                            {
                                let before = prev.footprint;
                                self.last_order[pass] = self.last_order[pass].max(before.order + 1);
                                if !self.pass_full[pass]
                                    && (before.bounds != footprint.bounds
                                        || before.signature != footprint.signature)
                                {
                                    add(&mut self.regions[pass], footprint.bounds);
                                    dirty_area_ub =
                                        dirty_area_ub.saturating_add(rect_area(footprint.bounds));
                                    if before.bounds != footprint.bounds {
                                        add(&mut self.regions[pass], before.bounds);
                                        dirty_area_ub =
                                            dirty_area_ub.saturating_add(rect_area(before.bounds));
                                    }
                                    if is_full_now(
                                        &mut self.regions[pass],
                                        frame.passes[pass].region,
                                        dirty_area_ub,
                                    ) {
                                        self.pass_full[pass] = true;
                                        partial_passes -= 1;
                                        if partial_passes == 0 && unique_sources {
                                            skip_maps = true;
                                        }
                                    }
                                }
                                prev_cursor += 1;
                            } else if !self.pass_full[pass] {
                                add(&mut self.regions[pass], footprint.bounds);
                                dirty_area_ub =
                                    dirty_area_ub.saturating_add(rect_area(footprint.bounds));
                                if is_full_now(
                                    &mut self.regions[pass],
                                    frame.passes[pass].region,
                                    dirty_area_ub,
                                ) {
                                    self.pass_full[pass] = true;
                                    partial_passes -= 1;
                                    if partial_passes == 0 && unique_sources {
                                        skip_maps = true;
                                    }
                                }
                            }
                            self.prepared.push(Entry {
                                key,
                                pass,
                                footprint,
                            });
                            continue;
                        }
                        let expected_before = self.correspondence.before(pass);
                        if let Some(prev) = self.previous.get(prev_cursor)
                            && expected_before == Some(prev.pass)
                            && prev.key == key
                        {
                            let before = prev.footprint;
                            if before.order + 1 < self.last_order[pass] {
                                self.regions[pass].mark_full();
                                if !self.pass_full[pass] {
                                    self.pass_full[pass] = true;
                                    partial_passes -= 1;
                                    if partial_passes == 0 && unique_sources {
                                        skip_maps = true;
                                    }
                                }
                            }
                            self.last_order[pass] = self.last_order[pass].max(before.order + 1);
                            if !self.pass_full[pass]
                                && (before.bounds != footprint.bounds
                                    || before.signature != footprint.signature)
                            {
                                add(&mut self.regions[pass], footprint.bounds);
                                dirty_area_ub =
                                    dirty_area_ub.saturating_add(rect_area(footprint.bounds));
                                if before.bounds != footprint.bounds {
                                    add(&mut self.regions[pass], before.bounds);
                                    dirty_area_ub =
                                        dirty_area_ub.saturating_add(rect_area(before.bounds));
                                }
                                if is_full_now(
                                    &mut self.regions[pass],
                                    frame.passes[pass].region,
                                    dirty_area_ub,
                                ) {
                                    self.pass_full[pass] = true;
                                    partial_passes -= 1;
                                    if partial_passes == 0 && unique_sources {
                                        skip_maps = true;
                                    }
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
                        aligned = false;
                        if partial_passes == 0 && unique_sources {
                            skip_maps = true;
                            self.prepared.push(Entry {
                                key,
                                pass,
                                footprint,
                            });
                            continue;
                        }
                        // Structural edit, insertion, deletion, or first frame:
                        // materialize the lookup tables lazily from the entries
                        // already processed and finish with exact general diffing.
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
                            if !self.pass_full[pass] {
                                self.pass_full[pass] = true;
                                partial_passes -= 1;
                            }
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
            if let Some((sp, old_pass)) = merge_stream {
                while let Some(prev) = self.previous.get(prev_cursor)
                    && prev.pass == old_pass
                    && prev.key.root == source.root
                    && prev.key.layer == source.layer
                    && prev.key.op < source_op_end
                {
                    if !self.pass_full[sp] {
                        add(&mut self.regions[sp], prev.footprint.bounds);
                        if region_covers(&self.regions[sp], frame.passes[sp].region) {
                            self.pass_full[sp] = true;
                            partial_passes -= 1;
                        }
                    }
                    prev_cursor += 1;
                }
            }
        }
        self.prepared_single_stream = all_sources_single_pass;
        if skip_maps {
            return;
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

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    #[expect(
        clippy::too_many_lines,
        reason = "parallel skip_maps collection and disjoint-slice copy merge"
    )]
    fn collect_skip_maps_parallel(
        &mut self,
        frame: &Frame,
        remaining: &[CommandSource],
        pass: usize,
        binding: u64,
        pool: &rayon::ThreadPool,
    ) -> bool {
        use rayon::prelude::*;

        let extent = self.regions[pass].extent();
        let commands = &frame.commands;
        let stops = &frame.stops;
        let instances = (!frame.instances.is_direct()).then(|| &frame.instances[..]);
        let append_source = |source: &CommandSource, out: &mut Vec<Entry>| -> bool {
            let mut first_instance = source.instances.start;
            for (offset, command) in commands[source.commands.clone()].iter().enumerate() {
                let command_instances = first_instance..command.instances_end;
                first_instance = command.instances_end;
                if command_instances.is_empty() {
                    continue;
                }
                let (bounds, first_signature) = if let Some(inst_sig) = command.first_sig
                    && command.bounds[0] < command.bounds[2]
                    && command.bounds[1] < command.bounds[3]
                {
                    (
                        bounds_to_u32_rect(command.bounds, extent.0, extent.1),
                        combine_signature(command, source, inst_sig, binding),
                    )
                } else if let Some(inst_buf) = instances {
                    let slice = &inst_buf[command_instances];
                    let bounds = if command.bounds[0] < command.bounds[2]
                        && command.bounds[1] < command.bounds[3]
                        && slice[0].meta[3] & (FLAG_HAS_CLIP << 24) == 0
                    {
                        bounds_to_u32_rect(command.bounds, extent.0, extent.1)
                    } else {
                        super::lower::union_region(
                            slice
                                .iter()
                                .map(|inst| clipped_bounds(inst, stops))
                                .filter(|b| b[0] < b[2] && b[1] < b[3]),
                            extent.0,
                            extent.1,
                        )
                    };
                    (
                        bounds,
                        signature(command, source, &slice[0], stops, binding),
                    )
                } else {
                    return false;
                };
                out.push(Entry {
                    key: Key {
                        root: source.root,
                        layer: source.layer,
                        op: source.first_op + offset,
                    },
                    pass,
                    footprint: Footprint {
                        order: source.commands.start + offset,
                        bounds,
                        signature: first_signature,
                    },
                });
            }
            true
        };

        if remaining.len() >= 4 {
            let num_chunks = (pool.current_num_threads() * 4).min(remaining.len()).max(1);
            let chunk_size = remaining.len().div_ceil(num_chunks);
            let active_chunks = remaining.len().div_ceil(chunk_size);
            if self.parallel_scratch.len() < active_chunks {
                self.parallel_scratch.resize_with(active_chunks, Vec::new);
            }
            let ok = pool.install(|| {
                self.parallel_scratch[..active_chunks]
                    .par_iter_mut()
                    .zip(remaining.par_chunks(chunk_size))
                    .all(|(out, slice)| {
                        out.clear();
                        let est: usize = slice.iter().map(|s| s.commands.len()).sum();
                        out.reserve(est);
                        for source in slice {
                            if !append_source(source, out) {
                                return false;
                            }
                        }
                        true
                    })
            });
            if !ok {
                return false;
            }
            let total: usize = self.parallel_scratch[..active_chunks]
                .iter()
                .map(Vec::len)
                .sum();
            let base = self.prepared.len();
            self.prepared.reserve(total);
            let mut spare = &mut self.prepared.spare_capacity_mut()[..total];
            let mut dsts = Vec::with_capacity(active_chunks);
            for chunk in &self.parallel_scratch[..active_chunks] {
                let (dst, rest) = spare.split_at_mut(chunk.len());
                spare = rest;
                dsts.push(dst);
            }
            pool.install(|| {
                dsts.into_par_iter()
                    .zip(self.parallel_scratch[..active_chunks].par_iter())
                    .for_each(|(dst, src)| {
                        if !src.is_empty() {
                            // SAFETY: `dst.len() == src.len()`, disjoint slices of `Copy` `Entry`.
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    src.as_ptr(),
                                    dst.as_mut_ptr().cast::<Entry>(),
                                    src.len(),
                                );
                            }
                        }
                    });
            });
            // SAFETY: every slot in `base..base + total` was initialized above.
            unsafe {
                self.prepared.set_len(base + total);
            }
            return true;
        }
        false
    }

    pub fn invalidate_pass(&mut self, frame: &Frame, index: usize) {
        add(&mut self.regions[index], frame.passes[index].region);
    }

    pub fn invalidate_range(&mut self, frame: &Frame, index: usize, range: &DrawRange) {
        let extent = self.regions[index].extent();
        let bounds = super::lower::union_region(
            frame.instances[range.instances.start as usize..range.instances.end as usize]
                .iter()
                .map(|inst| clipped_bounds(inst, &frame.stops)),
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
        self.previous_single_stream = self.prepared_single_stream;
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
            PAINT_PROJECTIVE if instance.meta[2] != u32::MAX => 3,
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
    let existing = region.rectangles();
    if existing.len() == MAX_SCISSORS {
        let mut boxes = [[0_u32; 4]; MAX_SCISSORS + 1];
        for (slot, rect) in boxes.iter_mut().zip(existing) {
            *slot = rect.xywh().into();
        }
        boxes[MAX_SCISSORS] = bounds;
        let mut len = MAX_SCISSORS + 1;
        reduce_boxes(&mut boxes, &mut len);
        region.clear();
        for &[bx, by, bw, bh] in &boxes[..len] {
            region.add(bx, by, bw, bh);
        }
        return;
    }
    region.add(x, y, width, height);
    if region.rectangles().len() <= MAX_SCISSORS {
        return;
    }
    collapse_overflow(region);
}

#[cold]
#[inline(never)]
fn collapse_overflow(region: &mut Region) {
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
    reduce_boxes(&mut boxes, &mut len);
    region.clear();
    for &[bx, by, bw, bh] in &boxes[..len] {
        region.add(bx, by, bw, bh);
    }
}

fn reduce_boxes(boxes: &mut [[u32; 4]], len: &mut usize) {
    coalesce_overlapping(boxes, len);
    while *len > MAX_SCISSORS {
        let mut best = (0, 1, u64::MAX);
        for i in 0..*len {
            for j in (i + 1)..*len {
                let joined = cover(boxes[i], boxes[j]);
                let waste =
                    box_area(joined).saturating_sub(box_area(boxes[i]) + box_area(boxes[j]));
                if waste < best.2 {
                    best = (i, j, waste);
                }
            }
        }
        boxes[best.0] = cover(boxes[best.0], boxes[best.1]);
        *len -= 1;
        boxes[best.1] = boxes[*len];
        coalesce_overlapping(boxes, len);
    }
}

const fn box_area(bounds: [u32; 4]) -> u64 {
    bounds[2] as u64 * bounds[3] as u64
}

const fn boxes_overlap(a: [u32; 4], b: [u32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

fn coalesce_overlapping(boxes: &mut [[u32; 4]], len: &mut usize) {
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

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "clamped non-negative surface coordinates fit u32"
)]
fn bounds_to_u32_rect(b: [f32; 4], width: u32, height: u32) -> [u32; 4] {
    if !b[0].is_finite() || !b[1].is_finite() || !b[2].is_finite() || !b[3].is_finite() {
        return [0, 0, 0, 0];
    }
    let wf = width as f32;
    let hf = height as f32;
    let x0 = (b[0] - 1.0).clamp(0.0, wf) as u32;
    let y0 = (b[1] - 1.0).clamp(0.0, hf) as u32;
    let rx1 = (b[2] + 1.0).clamp(0.0, wf);
    let ry1 = (b[3] + 1.0).clamp(0.0, hf);
    let tx1 = rx1 as u32;
    let ty1 = ry1 as u32;
    let x1 = (tx1 + u32::from(rx1 > tx1 as f32)).min(width);
    let y1 = (ty1 + u32::from(ry1 > ty1 as f32)).min(height);
    if x1 <= x0 || y1 <= y0 {
        [0, 0, 0, 0]
    } else {
        [x0, y0, x1 - x0, y1 - y0]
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

fn sources_are_disjoint(sources: &[CommandSource]) -> bool {
    if sources.len() <= 1 {
        return true;
    }
    if sources.len() > 32 {
        return false;
    }
    for i in 0..sources.len() {
        let a = &sources[i];
        let a_end = a.first_op + a.commands.len();
        for b in &sources[i + 1..] {
            if a.root == b.root && a.layer == b.layer {
                let b_end = b.first_op + b.commands.len();
                if a.first_op < b_end && b.first_op < a_end {
                    return false;
                }
            }
        }
    }
    true
}

#[inline]
fn hash_f32_pair(hash: &mut FxHasher, a: f32, b: f32) {
    hash.write_u64(u64::from(a.to_bits()) | (u64::from(b.to_bits()) << 32));
}

#[inline]
fn hash_f32x4(hash: &mut FxHasher, v: [f32; 4]) {
    hash_f32_pair(hash, v[0], v[1]);
    hash_f32_pair(hash, v[2], v[3]);
}

#[inline]
fn hash_shape(hash: &mut FxHasher, s: &Shape) {
    hash_f32_pair(hash, s.half[0], s.half[1]);
    hash_f32_pair(hash, s.aspect, s.exponent);
    hash_f32x4(hash, s.radii);
}

#[inline]
pub(super) fn compact_glyph_signature(
    bounds: [f32; 4],
    color: [f32; 4],
    entry_x: u16,
    entry_y: u16,
) -> std::num::NonZeroU64 {
    let mut hash = FxHasher::default();
    hash.write_u64(u64::from(KIND_GLYPH) | (u64::from(PAINT_SOLID) << 32));
    hash.write_u64(0);
    hash_f32_pair(&mut hash, bounds[0], bounds[1]);
    hash_f32_pair(&mut hash, bounds[2], bounds[3]);
    hash.write_u64(0);
    hash_f32_pair(&mut hash, color[0], color[1]);
    hash_f32_pair(&mut hash, color[2], color[3]);
    hash_f32_pair(&mut hash, f32::from(entry_x), f32::from(entry_y));
    hash.write_u64(0);
    std::num::NonZeroU64::new(hash.finish()).unwrap_or(std::num::NonZeroU64::MIN)
}

#[inline]
pub(super) fn instance_signature(instance: &Instance, stops: &[Stop]) -> std::num::NonZeroU64 {
    let mut hash = FxHasher::default();
    let kind = instance.meta[0];
    let paint = instance.meta[1];
    // Frame-local gradient offsets are allocation addresses, not paint.
    // Paint and geometry changes advance the retained emission revision.
    let meta2 = if kind == KIND_REGION || kind == KIND_POLYGON {
        instance.meta[2]
    } else {
        0
    };
    let meta3 = instance.meta[3];
    hash.write_u64(u64::from(kind) | (u64::from(paint) << 32));
    hash.write_u64(u64::from(meta2) | (u64::from(meta3) << 32));
    // Instance is 176 bytes (44 u32 / 22 u64 words), 4-byte aligned:
    // words 0..3 = affine[0..6]; word 3 = affine[6..8] (frame-local stop indices, skipped);
    // words 4..6 = bounds; words 6..10 = shape; words 10..14 = inner;
    // words 14..20 = color, uv, params; words 20..22 = meta (hashed above).
    let u32s: &[u32] = bytemuck::cast_slice(std::slice::from_ref(instance));
    let word = |i: usize| u64::from(u32s[2 * i]) | (u64::from(u32s[2 * i + 1]) << 32);
    let flags = meta3 >> 24;
    if kind == KIND_GLYPH && paint == PAINT_SOLID && flags == 0 {
        hash.write_u64(word(4));
        hash.write_u64(word(5));
        hash.write_u64(word(6));
        if instance.shape.aspect.to_bits() != 1.0_f32.to_bits() {
            hash.write_u64(word(7));
        }
        hash.write_u64(word(14));
        hash.write_u64(word(15));
        hash.write_u64(word(16));
        hash.write_u64(word(17));
        return std::num::NonZeroU64::new(hash.finish()).unwrap_or(std::num::NonZeroU64::MIN);
    }
    hash.write_u64(word(0));
    hash.write_u64(word(1));
    hash.write_u64(word(2));
    hash.write_u64(word(4));
    hash.write_u64(word(5));
    hash.write_u64(word(6));
    hash.write_u64(word(7));
    hash.write_u64(word(8));
    hash.write_u64(word(9));
    if flags & FLAG_HAS_INNER != 0 || kind >= KIND_CONVEX {
        hash.write_u64(word(10));
        hash.write_u64(word(11));
        hash.write_u64(word(12));
        hash.write_u64(word(13));
    }
    hash.write_u64(word(14));
    hash.write_u64(word(15));
    hash.write_u64(word(16));
    hash.write_u64(word(17));
    hash.write_u64(word(18));
    hash.write_u64(word(19));
    if flags & (FLAG_HAS_CLIP | FLAG_HAS_MASK) != 0 {
        let (clip_inv, clip) = read_clip_stops(stops, instance.clip_stop());
        hash_f32_pair(&mut hash, clip_inv[0], clip_inv[1]);
        hash_f32_pair(&mut hash, clip_inv[2], clip_inv[3]);
        hash_f32_pair(&mut hash, clip_inv[4], clip_inv[5]);
        hash_shape(&mut hash, &clip);
    }
    if has_grad_stop(paint) {
        let (grad, grad2) = read_grad_stop(stops, instance.grad_stop());
        hash_f32x4(&mut hash, grad);
        hash_f32x4(&mut hash, grad2);
    }
    std::num::NonZeroU64::new(hash.finish() | 1).expect("bit 0 is set")
}

#[inline]
fn combine_signature(
    command: &Command,
    source: &CommandSource,
    inst_sig: std::num::NonZeroU64,
    binding: u64,
) -> u64 {
    let mut hash = FxHasher::default();
    hash.write_u64(binding);
    hash.write_u64(command.revision);
    if let Some(epoch) = source.mask_epoch {
        hash.write_u64(epoch ^ 0x9e37_79b9_7f4a_7c15);
    }
    hash.write_u64(inst_sig.get());
    hash.finish()
}

fn signature(
    command: &Command,
    source: &CommandSource,
    instance: &Instance,
    stops: &[Stop],
    binding: u64,
) -> u64 {
    combine_signature(
        command,
        source,
        instance_signature(instance, stops),
        binding,
    )
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "GPU bounds are f32; clip math uses f64 before returning to that representation"
)]
pub(super) fn clipped_bounds(instance: &Instance, stops: &[Stop]) -> [f32; 4] {
    let bounds = super::lower::device_bbox(instance);
    if instance.meta[3] & (FLAG_HAS_CLIP << 24) == 0 {
        return bounds;
    }
    let (clip_inv, clip_shape) = read_clip_stops(stops, instance.clip_stop());
    let [xx, yx, xy, yy, tx, ty, _, _] = clip_inv.map(f64::from);
    let [half_x, half_y] = clip_shape.half.map(f64::from);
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
