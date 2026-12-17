//! Backward pixel demand through the frame's ordered image writes.
//!
//! Regions use each pass's virtual raster coordinates, never texture-local
//! coordinates. A read names its last prior writer so a frozen capture cannot
//! accidentally pull in a later write to the same allocation.

use cherenkov::damage::Region;
use rustc_hash::FxHashMap;

use super::plan::{ExecutionPlan, Read, ReadKind, corresponds};
use crate::render::{
    damage::add,
    lower::{Frame, Target},
    resolve,
};

pub(super) const fn is_persistent(target: Target) -> bool {
    matches!(
        target,
        Target::Part(_) | Target::Plane(_) | Target::Projected(_)
    )
}

#[derive(Default)]
pub struct Demand {
    passes: Vec<Region>,
    staging: FxHashMap<usize, Region>,
    surface_union: Option<Region>,
    overwritten: Vec<(Target, Region)>,
}

impl Demand {
    pub fn bytes(&self) -> u64 {
        self.surface_union
            .as_ref()
            .map_or(0, |region| region.heap_bytes().0)
            + (self.passes.capacity() * size_of::<Region>()
                + self.staging.capacity() * size_of::<(usize, Region)>()
                + self.overwritten.capacity() * size_of::<(Target, Region)>()) as u64
            + self
                .staging
                .values()
                .map(|region| region.heap_bytes().0)
                .sum::<u64>()
            + self
                .overwritten
                .iter()
                .map(|(_, region)| region.heap_bytes().0)
                .sum::<u64>()
            + self
                .passes
                .iter()
                .map(|region| region.heap_bytes().0)
                .sum::<u64>()
    }

    /// Diagnostic union of the raster scissors over persistent base-level
    /// outputs. This bounds touched pixels, not fragment invocations.
    pub fn output_pixels(&self, frame: &Frame) -> u64 {
        let mut outputs = FxHashMap::<Target, Region>::default();
        for (index, pass) in frame.passes.iter().enumerate() {
            if is_persistent(pass.target) {
                let [x, y, w, h] = pass.region;
                let output = outputs
                    .entry(pass.target)
                    .or_insert_with(|| Region::new((x + w, y + h)));
                for rect in self.pass(index).rectangles() {
                    let (x, y, w, h) = rect.xywh();
                    output.add(x, y, w, h);
                }
            }
        }
        outputs.values().map(Region::pixel_area).sum()
    }

    /// Root-output coverage, with overlapping compositor parts counted once.
    /// A single root pass already owns the union, so it needs no scratch.
    pub fn surface_pixels(&mut self, frame: &Frame, extent: (u32, u32)) -> u64 {
        let mut roots =
            frame.passes.iter().enumerate().filter_map(|(index, pass)| {
                matches!(pass.target, Target::Part(_)).then_some(index)
            });
        let Some(first) = roots.next() else {
            return 0;
        };
        let Some(second) = roots.next() else {
            return self.pass(first).pixel_area();
        };
        let union = self
            .surface_union
            .get_or_insert_with(|| Region::new(extent));
        if union.extent() == extent {
            union.clear();
        } else {
            *union = Region::new(extent);
        }
        for index in [first, second].into_iter().chain(roots) {
            for rect in self.passes[index].rectangles() {
                let (x, y, width, height) = rect.xywh();
                union.add(x, y, width, height);
            }
        }
        union.pixel_area()
    }

    pub fn raster_pass(&self, index: usize) -> &Region {
        self.staging.get(&index).unwrap_or_else(|| self.pass(index))
    }

    pub fn pass(&self, index: usize) -> &Region {
        &self.passes[index]
    }

    /// Fast path for a single full-screen pass whose damage already covers its
    /// entire region: avoids resetting and propagating empty dependency lists.
    #[inline]
    pub fn set_single_full(&mut self, region: [u32; 4]) {
        if !self.staging.is_empty() {
            self.staging.clear();
        }
        if !self.overwritten.is_empty() {
            self.overwritten.clear();
        }
        let extent = (region[0] + region[2], region[1] + region[3]);
        self.passes.truncate(1);
        if let Some(first) = self.passes.first_mut() {
            if first.extent() != extent {
                *first = Region::new(extent);
            }
            first.mark_full();
        } else {
            let mut r = Region::new(extent);
            r.mark_full();
            self.passes.push(r);
        }
    }

    /// Seed the last write of each persistent output, then propagate reads
    /// backward and persistent-target overwrites forward to a fixed point.
    /// The caller supplies the pixels that output must replace.
    pub fn update(
        &mut self,
        frame: &Frame,
        plan: &ExecutionPlan,
        mut output: impl FnMut(usize, Target, [u32; 4], &mut Region),
    ) {
        self.reset(frame);
        for (index, pass) in frame.passes.iter().enumerate().rev() {
            if is_persistent(pass.target)
                && !frame.passes[index + 1..]
                    .iter()
                    .any(|later| later.target == pass.target)
            {
                output(index, pass.target, pass.region, &mut self.passes[index]);
            }
        }
        self.overwritten
            .retain(|(target, _)| frame.passes.iter().any(|pass| pass.target == *target));
        loop {
            for index in (0..frame.passes.len()).rev() {
                if self.passes[index].is_empty() {
                    continue;
                }
                // The filter/shadow executors currently produce their whole
                // bounded image. Demand their entire input until their kernels
                // accept a restricted output and its sampling apron.
                if frame.filters.iter().any(|(pass, _)| *pass == index)
                    || frame.shadows.iter().any(|(pass, _)| *pass == index)
                    || frame.reduces.iter().any(|(pass, _)| *pass == index)
                {
                    let [x, y, w, h] = frame.passes[index].region;
                    add(&mut self.passes[index], [x, y, w, h]);
                }
                if let Some(read) = &plan.loads[index] {
                    self.read(index, read, false, frame);
                }
                if let Some(read) = &plan.backdrops[index] {
                    self.read(index, read, false, frame);
                }
                if let Some(read) = &plan.captures[index] {
                    let scaled = frame.passes[index]
                        .capture
                        .is_some_and(|capture| capture.resolve.is_some());
                    self.read(index, read, scaled, frame);
                }
                for (read, range) in plan.reads[index].iter().zip(&frame.passes[index].ranges) {
                    if let Some(read) = read {
                        if matches!(
                            range.source,
                            Some(crate::render::lower::Source::Projected(_))
                        ) {
                            // Persistent images are valid outside their seeded changes.
                            // Sampling them does not require rewriting unchanged texels.
                            continue;
                        }
                        let whole = read.kind != ReadKind::CorrespondingPixel
                            || !corresponds(frame, range, plan.images[read.image.0].region);
                        self.read(index, read, whole, frame);
                    }
                }
            }
            if !self.propagate_overwritten(frame) {
                break;
            }
        }
        self.prepare_staging(frame);
    }

    fn propagate_overwritten(&mut self, frame: &Frame) -> bool {
        // Persistent targets preserve prior-frame pixels outside each pass's
        // scissor. Whenever an earlier pass expands to write a larger region of
        // a persistent target (for instance after a filter, shadow, reduce, or
        // scaled capture expands its demand), every later pass writing that
        // target must cover the overwritten region so intermediate clears or
        // background draws are not left exposed.
        for (_, region) in &mut self.overwritten {
            region.clear();
        }
        let mut grew = false;
        for (index, pass) in frame.passes.iter().enumerate() {
            if !is_persistent(pass.target) {
                continue;
            }
            let [x, y, w, h] = pass.region;
            let extent = (x + w, y + h);
            if let Some((_, written)) = self
                .overwritten
                .iter()
                .find(|(target, _)| *target == pass.target)
            {
                let before = self.passes[index].pixel_area();
                for rect in written.rectangles() {
                    let x0 = rect.x0().max(x);
                    let y0 = rect.y0().max(y);
                    let x1 = rect.x1().min(x + w);
                    let y1 = rect.y1().min(y + h);
                    if x0 < x1 && y0 < y1 {
                        add(&mut self.passes[index], [x0, y0, x1 - x0, y1 - y0]);
                    }
                }
                if self.passes[index].pixel_area() > before {
                    grew = true;
                }
            }
            if !self.passes[index].is_empty() {
                let written = if let Some((_, written)) = self
                    .overwritten
                    .iter_mut()
                    .find(|(target, _)| *target == pass.target)
                {
                    if written.extent().0 < extent.0 || written.extent().1 < extent.1 {
                        let next_extent = (
                            written.extent().0.max(extent.0),
                            written.extent().1.max(extent.1),
                        );
                        let mut expanded = Region::new(next_extent);
                        for rect in written.rectangles() {
                            add(&mut expanded, rect.xywh().into());
                        }
                        *written = expanded;
                    }
                    written
                } else {
                    self.overwritten.push((pass.target, Region::new(extent)));
                    &mut self.overwritten.last_mut().expect("pushed entry").1
                };
                for rect in self.passes[index].rectangles() {
                    add(written, rect.xywh().into());
                }
            }
        }
        grew
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated capture scale maps clipped target pixels into the device extent"
    )]
    fn prepare_staging(&mut self, frame: &Frame) {
        self.staging.retain(|index, _| {
            frame
                .passes
                .get(*index)
                .is_some_and(|pass| resolve::of(pass).is_some() && resolve::staged(pass))
        });
        for (index, pass) in frame.passes.iter().enumerate() {
            let Some(resolve) = resolve::of(pass).filter(|_| resolve::staged(pass)) else {
                continue;
            };
            let extent = resolve.extent.into();
            let region = self
                .staging
                .entry(index)
                .or_insert_with(|| Region::new(extent));
            if region.extent() == extent {
                region.clear();
            } else {
                *region = Region::new(extent);
            }
            let scale = f64::from(resolve.scale);
            for rect in self.passes[index].rectangles() {
                let x0 = (f64::from(rect.x0()) / scale).floor() as u32;
                let y0 = (f64::from(rect.y0()) / scale).floor() as u32;
                let x1 = (f64::from(rect.x1()) / scale).ceil() as u32;
                let y1 = (f64::from(rect.y1()) / scale).ceil() as u32;
                add(region, [x0, y0, x1 - x0, y1 - y0]);
            }
        }
    }

    fn reset(&mut self, frame: &Frame) {
        self.passes.truncate(frame.passes.len());
        for (index, pass) in frame.passes.iter().enumerate() {
            let [x, y, w, h] = pass.region;
            let extent = (x + w, y + h);
            if let Some(region) = self.passes.get_mut(index) {
                if region.extent() == extent {
                    region.clear();
                } else {
                    *region = Region::new(extent);
                }
            } else {
                self.passes.push(Region::new(extent));
            }
        }
    }

    fn read(&mut self, index: usize, read: &Read, whole: bool, frame: &Frame) {
        let Some(writer) = read.writer else {
            // Retained projected images are already valid on entry.
            return;
        };
        assert!(writer < index, "a read must name an earlier writer");
        let (before, after) = self.passes.split_at_mut(index);
        let destination = &mut before[writer];
        let [x, y, w, h] = frame.passes[writer].region;
        if whole {
            add(destination, [x, y, w, h]);
        } else {
            for rect in after[0].rectangles() {
                let x0 = rect.x0().max(x);
                let y0 = rect.y0().max(y);
                let x1 = rect.x1().min(x + w);
                let y1 = rect.y1().min(y + h);
                if x0 < x1 && y0 < y1 {
                    add(destination, [x0, y0, x1 - x0, y1 - y0]);
                }
            }
        }
    }
}

/// Forward changes through ordered image writes. Unlike backward demand, this
/// records what changed, not all inputs needed to reproduce those pixels.
#[derive(Default)]
pub struct Changes {
    regions: Demand,
}

impl Changes {
    pub fn bytes(&self) -> u64 {
        self.regions.bytes()
    }

    pub fn pass(&self, index: usize) -> &Region {
        self.regions.pass(index)
    }

    pub fn update(
        &mut self,
        frame: &Frame,
        plan: &ExecutionPlan,
        mut changed: impl FnMut(usize, &mut Region),
    ) {
        self.regions.reset(frame);
        for index in 0..frame.passes.len() {
            changed(index, &mut self.regions.passes[index]);
            for read in [&plan.loads[index], &plan.backdrops[index]]
                .into_iter()
                .flatten()
            {
                self.read(index, read, false, frame);
            }
            if let Some(read) = &plan.captures[index] {
                let scaled = frame.passes[index]
                    .capture
                    .is_some_and(|capture| capture.resolve.is_some());
                self.read(index, read, scaled, frame);
            }
            for (read, range) in plan.reads[index].iter().zip(&frame.passes[index].ranges) {
                if let Some(read) = read {
                    if let Some(writer) = read.writer
                        && matches!(range.source, Some(crate::render::lower::Source::Projected(key)) if key.picture.is_some())
                    {
                        let (before, after) = self.regions.passes.split_at_mut(index);
                        picture_changes(frame, range, &before[writer], &mut after[0]);
                        continue;
                    }
                    let whole = read.kind != ReadKind::CorrespondingPixel
                        || !super::plan::corresponds(
                            frame,
                            range,
                            plan.images[read.image.0].region,
                        );
                    self.read(index, read, whole, frame);
                }
            }
            if !self.pass(index).is_empty()
                && (frame.filters.iter().any(|(pass, _)| *pass == index)
                    || frame.shadows.iter().any(|(pass, _)| *pass == index)
                    || frame.reduces.iter().any(|(pass, _)| *pass == index))
            {
                let [x, y, w, h] = frame.passes[index].region;
                add(&mut self.regions.passes[index], [x, y, w, h]);
            }
        }
    }

    fn read(&mut self, index: usize, read: &Read, whole: bool, frame: &Frame) {
        let Some(writer) = read.writer else {
            // Changes to externally retained images are seeded by their owner.
            return;
        };
        assert!(writer < index, "a read must name an earlier writer");
        let (before, after) = self.regions.passes.split_at_mut(index);
        let source = &before[writer];
        let destination = &mut after[0];
        let [x, y, w, h] = frame.passes[index].region;
        if whole {
            if !source.is_empty() {
                add(destination, [x, y, w, h]);
            }
        } else {
            for rect in source.rectangles() {
                let x0 = rect.x0().max(x);
                let y0 = rect.y0().max(y);
                let x1 = rect.x1().min(x + w);
                let y1 = rect.y1().min(y + h);
                if x0 < x1 && y0 < y1 {
                    add(destination, [x0, y0, x1 - x0, y1 - y0]);
                }
            }
        }
    }
}

/// Tile texels map through the exact common inverse uploaded to the shader.
/// The stored apron bounds all reconstruction taps, including mip filtering.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "mapped bounds are clipped to the destination's integer extent"
)]
fn picture_changes(
    frame: &Frame,
    range: &crate::render::lower::DrawRange,
    source: &Region,
    destination: &mut Region,
) {
    use cherenkov::kurbo::{Affine, Rect, Vec2};
    for instance in &frame.instances[range.instances.start as usize..range.instances.end as usize] {
        let (inverse, core, origin) = if instance.meta[2] == u32::MAX {
            let a = instance.affine;
            (
                Affine::new([
                    f64::from(a[0]),
                    f64::from(a[3]),
                    f64::from(a[1]),
                    f64::from(a[4]),
                    f64::from(a[2]),
                    f64::from(a[5]),
                ]),
                Rect::new(
                    f64::from(instance.color[0]),
                    f64::from(instance.color[1]),
                    f64::from(instance.color[2]),
                    f64::from(instance.color[3]),
                ),
                Vec2::new(f64::from(instance.uv[0]), f64::from(instance.uv[1])),
            )
        } else {
            let first = instance.meta[2] as usize;
            let stops = &frame.stops[first..first + 3];
            let w = f64::from(stops[2].color[2]);
            (
                Affine::new([
                    f64::from(stops[0].color[0]) / w,
                    f64::from(stops[1].color[0]) / w,
                    f64::from(stops[0].color[1]) / w,
                    f64::from(stops[1].color[1]) / w,
                    f64::from(stops[0].color[2]) / w,
                    f64::from(stops[1].color[2]) / w,
                ]),
                Rect::new(
                    f64::from(stops[0].offset),
                    f64::from(stops[0].pad[0]),
                    f64::from(stops[0].pad[1]),
                    f64::from(stops[0].pad[2]),
                ),
                Vec2::new(f64::from(stops[1].offset), f64::from(stops[1].pad[0])),
            )
        };
        let margin = core.origin().to_vec2() - origin;
        let forward = inverse.inverse();
        let [x0, y0, x1, y1] = instance.bounds.map(f64::from);
        let (width, height) = destination.extent();
        let bounds = Rect::new(x0, y0, x1, y1).intersect(Rect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
        for rect in source.rectangles() {
            let changed = (Rect::new(
                f64::from(rect.x0()),
                f64::from(rect.y0()),
                f64::from(rect.x1()),
                f64::from(rect.y1()),
            )
            .inflate(margin.x, margin.y)
                + origin)
                .intersect(core);
            if changed.is_zero_area() {
                continue;
            }
            let mapped = forward
                .transform_rect_bbox(changed)
                .expand()
                .intersect(bounds);
            if !mapped.is_zero_area() {
                add(
                    destination,
                    [
                        mapped.x0 as u32,
                        mapped.y0 as u32,
                        (mapped.x1 - mapped.x0) as u32,
                        (mapped.y1 - mapped.y0) as u32,
                    ],
                );
            }
        }
    }
}
