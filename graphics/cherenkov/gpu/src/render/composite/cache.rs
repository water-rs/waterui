//! Exact structural keys: changing paint values never repeats lifetime analysis.

use super::plan::{Combine, ExecutionPlan, Formats, Limits, Ordering, ReadKind};
use crate::render::composition::Materialization;
use crate::render::lower::{Frame, ImageSource, Pass, PipelineKind, Source, Target};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Draw {
    source: Option<Source>,
    read: ReadKind,
    combine: Combine,
    opaque: bool,
    count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PassShape {
    target: Target,
    capture: Option<Target>,
    /// Bit 0: clear, bit 1: `backdrop_copy`, bit 2: materialization boundary,
    /// bit 3: dense coverage-order pass.
    flags: u8,
    ranges: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Placement {
    color_range: crate::render::present::ColorRange,
    extended_range: bool,
    region: [u32; 4],
    filter_output: Option<(u32, u32)>,
    space: cherenkov::BlendSpace,
    transparent_clear: bool,
}

#[derive(Default)]
pub struct Cache {
    passes: Vec<PassShape>,
    draws: Vec<Draw>,
    placements: Vec<Placement>,
    samples: Vec<[u32; 6]>,
    /// Instance footprints (`kind`, `bounds`, `affine[0..6]`) cached only
    /// under [`Ordering::LocalReadByRegion`], where moving geometry can change
    /// run overlap and barrier placement (#2570).
    footprints: Vec<[u32; 11]>,
    /// The formats and the executor mode the cached structure was
    /// analyzed under: `Ok` limits for a native partition, `Err` for a
    /// portable graph attributed to that reason.
    settings: Option<(Formats, Result<Limits, Materialization>)>,
}

impl Cache {
    pub const fn bytes(&self) -> u64 {
        (self.passes.capacity() * std::mem::size_of::<PassShape>()
            + self.draws.capacity() * std::mem::size_of::<Draw>()
            + self.placements.capacity() * std::mem::size_of::<Placement>()
            + self.samples.capacity() * std::mem::size_of::<[u32; 6]>()
            + self.footprints.capacity() * std::mem::size_of::<[u32; 11]>()) as u64
    }

    /// Returns whether lifetime analysis changed. Geometry-only updates
    /// retain image identities and recompute attachment eligibility.
    ///
    /// `limits` is what the backend's tile executor can hold, or why it
    /// has none: `Ok` builds the native partition, `Err` the portable
    /// dependency graph attributed to that reason (#2558).
    pub fn update(
        &mut self,
        plan: &mut ExecutionPlan,
        frame: &Frame,
        formats: Formats,
        limits: Result<Limits, Materialization>,
    ) -> bool {
        let pass_shapes = || {
            frame
                .passes
                .iter()
                .enumerate()
                .map(|(index, pass)| PassShape {
                    target: pass.target,
                    capture: pass.capture.map(|capture| capture.copy_from),
                    flags: u8::from(pass.clear.is_some())
                        | (u8::from(pass.backdrop_copy.is_some()) << 1)
                        | (u8::from(super::plan::materialization_boundary(frame, index)) << 2)
                        | (u8::from(super::plan::dense_coverage_pass(pass)) << 3),
                    ranges: pass.ranges.len(),
                })
        };
        let draws = || {
            frame
                .passes
                .iter()
                .flat_map(|pass| pass.ranges.iter())
                .map(|range| Draw {
                    source: range.source,
                    read: super::plan::read_kind(frame, range),
                    combine: super::plan::combine(frame, range),
                    opaque: !matches!(
                        range.pipeline,
                        PipelineKind::SrcOver | PipelineKind::Replace
                    ) || matches!(
                        range.image,
                        Some(ImageSource::Content(_) | ImageSource::Shader(_))
                    ),
                    count: range.instances.len(),
                })
        };
        let changed = self.settings != Some((formats, limits))
            || !self.passes.iter().copied().eq(pass_shapes())
            || !self.draws.iter().copied().eq(draws());
        if changed {
            self.passes.clear();
            self.passes.extend(pass_shapes());
            self.draws.clear();
            self.draws.extend(draws());
            self.settings = Some((formats, limits));
            *plan = ExecutionPlan::build(frame, formats, limits);
        }
        let placements = || {
            frame.passes.iter().enumerate().map(|(index, pass)| {
                placement(
                    pass,
                    super::plan::requires_extended_range(frame, index),
                    frame.filter_output_size(index),
                )
            })
        };
        let samples = || {
            frame
                .passes
                .iter()
                .flat_map(|pass| &pass.ranges)
                .filter(|range| range.source.is_some())
                .flat_map(|range| {
                    &frame.instances[range.instances.start as usize..range.instances.end as usize]
                })
                .map(|inst| sample_key(inst, &frame.stops))
        };
        let track_footprints = matches!(
            limits,
            Ok(Limits {
                ordering: Ordering::LocalReadByRegion,
                ..
            })
        );
        let footprints = || {
            frame
                .passes
                .iter()
                .flat_map(|pass| &pass.ranges)
                .flat_map(|range| {
                    &frame.instances[range.instances.start as usize..range.instances.end as usize]
                })
                .map(footprint_key)
        };
        let moved = !self.placements.iter().copied().eq(placements())
            || !self.samples.iter().copied().eq(samples())
            || (track_footprints && !self.footprints.iter().copied().eq(footprints()));
        if changed || moved {
            self.placements.clear();
            self.placements.extend(placements());
            self.samples.clear();
            self.samples.extend(samples());
            self.footprints.clear();
            if track_footprints {
                self.footprints.extend(footprints());
            }
            if !changed {
                plan.update_placement(frame, formats, limits);
            }
        }
        changed
    }
}

fn placement(pass: &Pass, extended_range: bool, filter_output: Option<(u32, u32)>) -> Placement {
    Placement {
        color_range: pass.color_range,
        extended_range,
        region: pass.region,
        filter_output,
        space: pass.space,
        transparent_clear: pass
            .clear
            .is_some_and(|clear| clear.iter().all(|v| *v == 0.0)),
    }
}

const fn sample_key(
    instance: &crate::render::instance::Instance,
    stops: &[crate::render::instance::Stop],
) -> [u32; 6] {
    let idx = instance.grad_stop() as usize;
    let (gx, gy) = if crate::render::instance::has_grad_stop(instance.meta[1]) && idx < stops.len()
    {
        let s = stops[idx];
        (s.color[0], s.color[1])
    } else {
        (0.0, 0.0)
    };
    [
        gx.to_bits(),
        gy.to_bits(),
        instance.bounds[0].to_bits(),
        instance.bounds[1].to_bits(),
        instance.bounds[2].to_bits(),
        instance.bounds[3].to_bits(),
    ]
}

const fn footprint_key(instance: &crate::render::instance::Instance) -> [u32; 11] {
    [
        instance.meta[0],
        instance.bounds[0].to_bits(),
        instance.bounds[1].to_bits(),
        instance.bounds[2].to_bits(),
        instance.bounds[3].to_bits(),
        instance.affine[0].to_bits(),
        instance.affine[1].to_bits(),
        instance.affine[2].to_bits(),
        instance.affine[3].to_bits(),
        instance.affine[4].to_bits(),
        instance.affine[5].to_bits(),
    ]
}
