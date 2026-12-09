use std::ops::Range;

use super::*;
use crate::render::composite::plan::{Formats, Limits, Ordering};
use crate::render::composition::Materialization;
use crate::render::instance::{Instance, KIND_SPAN};
use crate::render::lower::{DrawRange, Pass, ShaderVariant};

fn pass(target: Target, clear: bool, source: Option<Source>, instance: u32) -> Pass {
    Pass {
        color_range: crate::render::present::ColorRange::Standard,
        target,
        clear: clear.then_some([0.0; 4]),
        ranges: vec![DrawRange {
            source,
            image: None,
            mask: None,
            pipeline: PipelineKind::SrcOver,
            variant: ShaderVariant::Full,
            instances: instance..instance + 1,
            gpu: None,
        }],
        space: cherenkov::BlendSpace::Linear,
        region: [0, 0, 16, 16],
        backdrop_copy: None,
        capture: None,
        tier_ranges: [Range::default(), Range::default()],
        has_opaque_interior: true,
        has_analytic_path: false,
        vertex_flags: 0,
        hoisted_waves: Vec::new(),
    }
}

/// A tile executor with `slots` attachment slots, the engine's
/// attachment format, and per-pixel ordering within a pass — the Apple
/// backend's shape, with the slot count under test.
fn limits(slots: u8) -> Limits {
    Limits {
        slots,
        format: wgpu::TextureFormat::Rgba16Float,
        ordering: Ordering::PerPixel,
    }
}

/// A working-format surface with isolation scratches in `scratch`.
const fn formats(scratch: wgpu::TextureFormat) -> Formats {
    Formats {
        content: false,
        surface: wgpu::TextureFormat::Rgba16Float,
        scratch,
    }
}

fn frame(passes: Vec<Pass>) -> Frame {
    let mut frame = Frame::default();
    frame.instances = passes
        .iter()
        .map(|pass| {
            let mut instance = Instance::new(KIND_SPAN);
            instance.bounds = [0.0, 0.0, 16.0, 16.0];
            if pass.ranges[0].source.is_some() {
                instance.meta[1] = PAINT_TEXTURE;
                let idx =
                    crate::render::instance::push_grad_stop(&mut frame.stops, [0.0; 4], [0.0; 4]);
                instance.set_grad_stop(idx);
            }
            instance
        })
        .collect();
    frame.passes = passes;
    frame
}

fn set_grad_xy(frame: &mut Frame, inst_idx: usize, x: f32, y: f32) {
    let stop = frame.instances[inst_idx].grad_stop() as usize;
    frame.stops[stop].color[0] = x;
    frame.stops[stop].color[1] = y;
}

#[test]
fn scratch_generations_do_not_alias_lifetimes() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(2)),
    );
    let first = plan.targets[1];
    let second = plan.targets[3];
    assert_ne!(first, second);
    assert_eq!(plan.images[first.0].generation, 0);
    assert_eq!(plan.images[second.0].generation, 1);
    assert_eq!(plan.materialization(1), None);
    assert_eq!(plan.materialization(3), None);
    // Leading Part(0) and both scratch generations store into the same part
    // image, so one native pass carries the whole frame and the second
    // generation reuses the first's slot.
    let epoch = plan
        .epoch_at(0)
        .expect("one epoch covers part and both generations");
    assert_eq!(epoch.passes, 0..5);
    assert_eq!(epoch.slots, 2);
    let op = |pass: usize| {
        epoch
            .ops
            .iter()
            .find(|op| op.pass == pass)
            .expect("every pass of the epoch has an op")
    };
    assert_eq!(op(0).target, 0);
    assert!(op(0).begin);
    assert_eq!(op(1).target, op(3).target);
    assert!(op(3).begin);
}

/// Intervals that store into the same logical image back to back are one
/// native pass: the output never leaves the executor's slot zero between
/// them. A clear of that output starts a new logical image generation, so
/// the two epochs stay separate passes even though each absorbs its own
/// leading clear pass.
#[test]
fn a_cleared_output_separates_two_native_passes() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Part(0), true, None, 3),
        pass(Target::Scratch(0), true, None, 4),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 5),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    assert_ne!(plan.targets[2], plan.targets[5]);
    assert_eq!(plan.epoch_at(0).expect("first epoch").passes, 0..3);
    assert_eq!(plan.epoch_at(3).expect("second epoch").passes, 3..6);
    assert_eq!(plan.epochs().count(), 2);
}

/// A slot a coalesced epoch reuses still holds the previous image's
/// pixels. The clear the executor draws covers every region the new
/// image is written over, which with `corresponds` bounding its reads is
/// what that image's own clear answered before the intervals shared a
/// pass.
#[test]
fn a_reused_slot_clears_every_region_its_image_covers() {
    let mut passes = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        // The second generation opens over a 4×4 corner and is then
        // written again over 8×8, two passes before it is read.
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Scratch(0), false, None, 4),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 5),
    ];
    passes[3].region = [0, 0, 4, 4];
    passes[4].region = [0, 0, 8, 8];
    let mut frame = frame(passes);
    // The read corresponds to the image's own region, as `epoch` demands.
    frame.instances[5].bounds = [0.0, 0.0, 4.0, 4.0];
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    let epoch = plan
        .epoch_at(0)
        .expect("one epoch covers part and both generations");
    assert_eq!(epoch.passes, 0..6);
    let op = |pass: usize| {
        epoch
            .ops
            .iter()
            .find(|op| op.pass == pass)
            .expect("every pass of the epoch has an op")
    };
    assert_eq!(op(1).target, op(3).target);
    // The reuse clears all 8×8 the epoch writes the image over, not just
    // the 4×4 the opening draw covers.
    assert!(op(3).begin);
    assert_eq!(op(3).clear_region, [0, 0, 8, 8]);
    assert_eq!(plan.materialization(3), None);
}

#[test]
fn attachment_budget_materializes_outer_image_without_recomputing() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Scratch(1), true, None, 2),
        pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(2)),
    );
    assert_eq!(plan.materialization(1), Some(Materialization::SlotLimit));
    assert_eq!(plan.materialization(2), None);
    // Pass 1 opens Scratch(0) (materialized for SlotLimit) and is absorbed as
    // slot 0 of the inner epoch storing into Scratch(0).
    assert_eq!(plan.epoch_at(1).unwrap().passes, 1..4);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    assert_eq!(plan.materialization(1), None);
    assert_eq!(plan.materialization(2), None);
    assert_eq!(plan.epoch_at(0).unwrap().passes, 0..5);
}

/// A nested group's slot is free the moment it composites into its
/// parent, so two siblings of one parent share one slot and the epoch
/// binds two attachments, not three.
#[test]
fn sibling_groups_reuse_one_slot() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Scratch(1), true, None, 2),
        pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 3),
        pass(Target::Scratch(1), true, None, 4),
        pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 5),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 6),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    let epoch = plan.epoch_at(0).expect("one epoch covers the whole tree");
    assert_eq!(epoch.passes, 0..7);
    // Slot zero stores the part; the parent group and the two siblings
    // in turn occupy the other two.
    assert_eq!(epoch.slots, 3);
    let slot = |pass: usize| {
        epoch
            .ops
            .iter()
            .find(|op| op.pass == pass)
            .expect("every pass of the epoch has an op")
            .target
    };
    assert_eq!(slot(6), 0);
    assert_eq!(slot(1), slot(3));
    assert_eq!(slot(1), slot(5));
    // The second sibling is a new logical image that lands in the slot
    // the first one vacated at pass 3.
    assert_ne!(plan.targets[2], plan.targets[4]);
    assert_eq!(slot(2), slot(4));
    assert_ne!(slot(2), slot(1));
    for pass in 1..6 {
        assert_eq!(plan.materialization(pass), None);
    }
}

/// With no executor a backend supplies no limits, so nothing is planned:
/// every pass keeps its backed attachment and the frame is attributed to
/// the missing executor (#2549).
#[test]
fn an_unplanned_frame_names_the_missing_executor() {
    let plan = ExecutionPlan::default();
    assert!(!plan.is_planned());
    assert_eq!(plan.bytes(), 0);
    for pass in 0..4 {
        assert_eq!(
            plan.materialization(pass),
            Some(Materialization::NoExecutor)
        );
        assert!(!plan.contains_native_pass(pass));
        assert!(plan.epoch_at(pass).is_none());
        assert_eq!(plan.attachment_origin(pass), None);
    }
    assert_eq!(plan.epochs().count(), 0);
}

#[test]
fn materialized_images_keep_generations_without_a_tile_executor() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ]);
    let mut cache = crate::render::composite::cache::Cache::default();
    let mut plan = ExecutionPlan::default();
    let format = formats(wgpu::TextureFormat::Rgba16Float);
    assert!(cache.update(&mut plan, &frame, format, Err(Materialization::NoExecutor)));
    assert_ne!(plan.targets[1], plan.targets[3]);
    assert_eq!(plan.reads[2][0].as_ref().unwrap().image, plan.targets[1]);
    assert_eq!(plan.reads[4][0].as_ref().unwrap().image, plan.targets[3]);
    assert_eq!(plan.materialization(1), Some(Materialization::NoExecutor));
    assert_eq!(plan.epochs().count(), 0);
    assert!(!cache.update(&mut plan, &frame, format, Err(Materialization::NoExecutor)));
    assert!(cache.update(&mut plan, &frame, format, Ok(limits(2))));
    assert_eq!(plan.materialization(1), None);
}

/// An executor that orders slot accesses only between passes cannot hold
/// an epoch at all: every draw of one would read what an earlier draw of
/// the same pass wrote.
#[test]
fn per_pass_ordering_admits_no_epoch() {
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(Limits {
            ordering: Ordering::PerPass,
            ..limits(4)
        }),
    );
    assert!(plan.is_planned());
    assert_eq!(plan.epochs().count(), 0);
    assert_eq!(plan.materialization(1), Some(Materialization::Ordering));
}

#[test]
fn neighborhood_reads_and_overlapping_snapshots_materialize() {
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    frame.instances[2].meta[1] = crate::render::instance::PAINT_BACKDROP;
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    assert!(plan.epoch_at(1).is_none());
    assert_eq!(
        plan.materialization(1),
        Some(Materialization::NeighborhoodRead)
    );
    frame.instances[2].meta[1] = PAINT_TEXTURE;
    frame.passes[2].backdrop_copy = Some([0, 0, 16, 16]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    assert!(plan.epoch_at(0).is_some());
    frame.instances.push(frame.instances[2]);
    frame.passes[2].ranges[0].instances.end = 4;
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Ok(limits(4)),
    );
    assert!(plan.epoch_at(0).is_none());
    assert!(plan.epoch_at(1).is_none());
    assert_eq!(
        plan.materialization(1),
        Some(Materialization::FrozenSnapshot)
    );
}

#[test]
fn cached_paint_updates_preserve_lifetimes_and_motion_rechecks_locality() {
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    let mut cache = crate::render::composite::cache::Cache::default();
    let mut plan = ExecutionPlan::default();
    let format = formats(wgpu::TextureFormat::Rgba16Float);
    assert!(cache.update(&mut plan, &frame, format, Ok(limits(2))));
    let image = plan.targets[1];
    frame.instances[1].color = [1.5, 0.3, 0.0, 0.8];
    frame.instances[2].params[1] = 0.5;
    assert!(!cache.update(&mut plan, &frame, format, Ok(limits(2))));
    assert_eq!(plan.targets[1], image);
    assert!(plan.epoch_at(0).is_some());
    // The read no longer corresponds to this framebuffer pixel. Reusing
    // the old epoch would fetch a different pixel than the canonical path.
    set_grad_xy(&mut frame, 2, 1.0, 0.0);
    assert!(!cache.update(&mut plan, &frame, format, Ok(limits(2))));
    assert_eq!(plan.targets[1], image);
    assert!(plan.epoch_at(0).is_none());
    assert!(plan.epoch_at(1).is_none());
    assert_eq!(
        plan.materialization(1),
        Some(Materialization::NeighborhoodRead)
    );
    set_grad_xy(&mut frame, 2, 0.0, 0.0);
    assert!(!cache.update(&mut plan, &frame, format, Ok(limits(2))));
    assert!(plan.epoch_at(0).is_some());
    assert!(cache.update(&mut plan, &frame, format, Err(Materialization::NoExecutor)));
    assert_eq!(plan.epochs().count(), 0);
    assert_eq!(plan.targets[1], image);
    frame.passes[1].region = [1, 1, 8, 8];
    assert!(!cache.update(&mut plan, &frame, format, Err(Materialization::NoExecutor)));
    assert_eq!(plan.images[image.0].region, [1, 1, 8, 8]);
    assert_eq!(
        plan.reads[2][0].as_ref().expect("scratch read").writer,
        Some(1)
    );
    assert_eq!(plan.materialization(1), Some(Materialization::NoExecutor));
}

/// Every reason the planner can name, each from the frame shape that
/// provokes it (#2547). The three remaining reasons are asserted where
/// their behaviour is already tested: `SlotLimit` in
/// `attachment_budget_materializes_outer_image_without_recomputing`,
/// `NeighborhoodRead` and `FrozenSnapshot` in
/// `neighborhood_reads_and_overlapping_snapshots_materialize`.
#[test]
fn every_materialization_reason_is_attributed() {
    let format = wgpu::TextureFormat::Rgba16Float;
    let fuses = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ];

    // A surface part is the frame's output: never an epoch's intermediate.
    let plan = ExecutionPlan::build(&frame(fuses.clone()), formats(format), Ok(limits(4)));
    assert_eq!(plan.materialization(0), Some(Materialization::Persistent));
    assert_eq!(plan.materialization(1), None);

    // Written and never read: no producer-to-consumer interval at all.
    let plan = ExecutionPlan::build(
        &frame(vec![
            pass(Target::Part(0), true, None, 0),
            pass(Target::Scratch(0), true, None, 1),
        ]),
        formats(format),
        Ok(limits(4)),
    );
    assert_eq!(plan.materialization(1), Some(Materialization::NoInterval));

    // The last consumer writes the image itself, so the interval has no
    // other image to store into.
    let plan = ExecutionPlan::build(
        &frame(vec![
            pass(Target::Part(0), true, None, 0),
            pass(Target::Scratch(0), true, None, 1),
            pass(Target::Scratch(0), false, Some(Source::Scratch(0)), 2),
        ]),
        formats(format),
        Ok(limits(4)),
    );
    assert_eq!(
        plan.materialization(1),
        Some(Materialization::OutputNotEligible)
    );

    // An inner image whose last consumer is past the interval's end
    // escapes it.
    let plan = ExecutionPlan::build(
        &frame(vec![
            pass(Target::Part(0), true, None, 0),
            pass(Target::Scratch(0), true, None, 1),
            pass(Target::Scratch(1), true, None, 2),
            pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 3),
            pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
            pass(Target::Part(0), false, Some(Source::Scratch(1)), 5),
        ]),
        formats(format),
        Ok(limits(4)),
    );
    assert_eq!(plan.materialization(1), Some(Materialization::External));

    // A scratch format the tile attachments cannot carry.
    let plan = ExecutionPlan::build(
        &frame(fuses.clone()),
        formats(wgpu::TextureFormat::Rgba8Unorm),
        Ok(limits(4)),
    );
    assert_eq!(plan.materialization(1), Some(Materialization::Format));

    // The second write composites in a different space than the image it
    // continues: fusing would move the conversion point.
    let mut shifted = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Scratch(0), false, None, 2),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 3),
    ]);
    shifted.passes[2].space = cherenkov::BlendSpace::SrgbEncoded;
    let plan = ExecutionPlan::build(&shifted, formats(format), Ok(limits(4)));
    assert_eq!(plan.materialization(1), Some(Materialization::BlendSpace));

    // The intermediate covers pixels the epoch's attachment region, which
    // is its output's, does not.
    let mut wider = frame(fuses.clone());
    wider.passes[1].region = [0, 0, 32, 32];
    let plan = ExecutionPlan::build(&wider, formats(format), Ok(limits(4)));
    assert_eq!(plan.materialization(1), Some(Materialization::Region));

    // A blend the on-chip executor does not implement.
    let mut projective = frame(fuses);
    projective.passes[2].ranges[0].pipeline = PipelineKind::Projective {
        replace: false,
        affine: false,
    };
    let plan = ExecutionPlan::build(&projective, formats(format), Ok(limits(4)));
    assert_eq!(
        plan.materialization(1),
        Some(Materialization::UnsupportedOp)
    );
}

#[test]
fn frame_report_attributes_the_epoch_and_the_traffic_around_it() {
    use crate::render::composition::{self, AttachmentBytes, ImageKind};

    // 16x16 rgba16float: the fixture's region in the attachment format.
    const REGION_BYTES: u64 = 16 * 16 * 8;

    let format = wgpu::TextureFormat::Rgba16Float;
    let fused = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    let plan = ExecutionPlan::build(&fused, formats(format), Ok(limits(4)));
    let report = composition::frame_report(
        7,
        3,
        &fused,
        &plan,
        AttachmentBytes {
            peak_reserved_bytes: REGION_BYTES,
            peak_committed_bytes: Some(0),
            peak_backed_bytes: 4 * REGION_BYTES,
        },
        Vec::new(),
        256,
    );

    assert_eq!((report.frame, report.surface, report.passes), (7, 3, 3));
    assert_eq!(report.epochs.len(), 1);
    assert_eq!(report.epochs[0].passes, 0..3);
    assert_eq!(report.epochs[0].slots, 2);
    assert_eq!(report.epochs[0].on_chip_images, 1);
    // The scratch stays in a slot; only the part reaches memory.
    assert_eq!(report.on_chip.len(), 1);
    assert_eq!(report.on_chip[0].kind, ImageKind::Scratch);
    assert_eq!(report.on_chip[0].logical_bytes, REGION_BYTES);
    assert_eq!(report.materialized.len(), 1);
    assert_eq!(report.materialized[0].kind, ImageKind::Part);
    assert_eq!(report.materialized[0].reason, Materialization::Persistent);
    assert_eq!(report.attachments.peak_reserved_bytes, REGION_BYTES);
    assert_eq!(report.attachments.peak_committed_bytes, Some(0));
    assert_eq!(report.attachments.peak_backed_bytes, 4 * REGION_BYTES);
    // One intermediate written, read once, ordered by the epoch itself.
    assert_eq!(report.traffic.logical_bytes_written, REGION_BYTES);
    assert_eq!(report.traffic.logical_bytes_read, REGION_BYTES);
    assert_eq!(report.traffic.logical_bytes_copied, 0);
    assert_eq!(report.traffic.barriers, 0);
    assert!(report.pipelines.is_empty());

    // The same frame with a neighborhood read: the planner materializes
    // the intermediate, and the read of it becomes an ordered boundary.
    let mut blurred = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    blurred.instances[2].meta[1] = crate::render::instance::PAINT_BACKDROP;
    let plan = ExecutionPlan::build(&blurred, formats(format), Ok(limits(4)));
    let report = composition::frame_report(
        8,
        3,
        &blurred,
        &plan,
        AttachmentBytes::default(),
        Vec::new(),
        256,
    );
    assert!(report.epochs.is_empty());
    assert!(report.on_chip.is_empty());
    let scratch = report
        .materialized
        .iter()
        .find(|image| image.kind == ImageKind::Scratch)
        .expect("the intermediate is materialized");
    assert_eq!(scratch.reason, Materialization::NeighborhoodRead);
    assert_eq!(scratch.logical_bytes, REGION_BYTES);
    assert_eq!(report.traffic.barriers, 1);

    // The sink hands the recorded reports back in order, once.
    let sink = composition::Sink::new();
    assert!(sink.is_empty());
    sink.record(report.clone());
    sink.record(report);
    assert_eq!(sink.len(), 2);
    let drained = sink.take();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].frame, 8);
    assert!(sink.take().is_empty());
}

#[test]
fn capture_dependencies_freeze_the_last_prior_writer() {
    let capture_target = Target::Backdrop {
        group: 7,
        region: 0,
    };
    let mut capture = pass(capture_target, true, None, 2);
    capture.capture = Some(crate::render::lower::Capture {
        group: 7,
        region: 0,
        copy_from: Target::Scratch(0),
        resolve: None,
        levels: 1,
    });
    let frame = frame(vec![
        pass(Target::Scratch(0), true, None, 0),
        pass(Target::Scratch(0), false, None, 1),
        capture,
        pass(Target::Scratch(0), false, None, 3),
        pass(Target::Part(0), true, Some(Source::Scratch(0)), 4),
        pass(Target::Scratch(0), true, None, 5),
        pass(Target::Part(1), true, Some(Source::Scratch(0)), 6),
    ]);
    let format = formats(wgpu::TextureFormat::Rgba16Float);
    let native = ExecutionPlan::build(&frame, format, Ok(limits(4)));
    let portable = ExecutionPlan::build(&frame, format, Err(Materialization::NoExecutor));
    for plan in [&native, &portable] {
        assert!(plan.loads[0].is_none());
        let continued = plan.loads[1].as_ref().expect("load retains earlier writes");
        assert_eq!(continued.writer, Some(0));
        assert_eq!(continued.image, plan.targets[0]);
        assert_eq!(plan.loads[3].as_ref().expect("later load").writer, Some(1));
        assert!(
            plan.loads[5].is_none(),
            "clear severs the old image dependency"
        );
        let capture = plan.captures[2]
            .as_ref()
            .expect("capture has a read dependency");
        assert_eq!(capture.writer, Some(1));
        assert_eq!(capture.image, plan.targets[0]);
        assert_eq!(capture.kind, ReadKind::FrozenSnapshot);
        let later = plan.reads[4][0].as_ref().expect("read after continuation");
        assert_eq!(later.writer, Some(3));
        assert_eq!(later.image, capture.image);
        let cleared = plan.reads[6][0].as_ref().expect("read after clear");
        assert_eq!(cleared.writer, Some(5));
        assert_ne!(cleared.image, capture.image);
    }
    assert_eq!(native.targets, portable.targets);
    assert_eq!(portable.epochs().count(), 0);
    assert!(portable.is_planned());
    for pass in 0..frame.passes.len() {
        assert_eq!(
            portable.materialization(pass),
            Some(Materialization::NoExecutor)
        );
    }
}

#[test]
fn demand_follows_frozen_writes_and_severs_cleared_generations() {
    let backdrop = Target::Backdrop {
        group: 9,
        region: 0,
    };
    let mut capture = pass(backdrop, true, None, 2);
    capture.capture = Some(crate::render::lower::Capture {
        group: 9,
        region: 0,
        copy_from: Target::Scratch(0),
        resolve: None,
        levels: 1,
    });
    let frame = frame(vec![
        pass(Target::Scratch(0), true, None, 0),
        pass(Target::Scratch(0), false, None, 1),
        capture,
        pass(Target::Scratch(0), false, None, 3),
        pass(
            Target::Part(0),
            true,
            Some(Source::Backdrop {
                group: 9,
                region: 0,
            }),
            4,
        ),
        pass(Target::Scratch(0), true, None, 5),
        pass(Target::Part(1), true, Some(Source::Scratch(0)), 6),
    ]);
    let mut demand = crate::render::composite::demand::Demand::default();
    for plan in [
        ExecutionPlan::build(
            &frame,
            formats(wgpu::TextureFormat::Rgba16Float),
            Err(Materialization::NoExecutor),
        ),
        ExecutionPlan::build(
            &frame,
            formats(wgpu::TextureFormat::Rgba16Float),
            Ok(limits(4)),
        ),
    ] {
        let mut changes = crate::render::composite::demand::Changes::default();
        changes.update(&frame, &plan, |index, region| {
            if index == 0 {
                region.add(2, 3, 4, 5);
            }
        });
        for index in [0, 1, 2, 3, 4] {
            assert_eq!(changes.pass(index).pixel_area(), 20, "changed pass {index}");
        }
        for index in [5, 6] {
            assert!(changes.pass(index).is_empty(), "cleared generation {index}");
        }
        changes.update(&frame, &plan, |index, region| {
            if index == 3 {
                region.add(2, 3, 4, 5);
            }
        });
        assert!(
            changes.pass(4).is_empty(),
            "frozen capture excludes later writes"
        );
        demand.update(&frame, &plan, |_, target, _, region| {
            if target == Target::Part(0) {
                region.add(2, 3, 4, 5);
            }
        });
        for index in [0, 1, 2, 4] {
            assert_eq!(demand.pass(index).pixel_area(), 20, "pass {index}");
        }
        for index in [3, 5, 6] {
            assert!(demand.pass(index).is_empty(), "unneeded pass {index}");
        }
        // Disjoint updates stay disjoint across prior writers and captures so
        // the clean gap between them is neither demanded nor rasterized.
        demand.update(&frame, &plan, |_, target, _, region| {
            if target == Target::Part(0) {
                region.add(2, 3, 2, 2);
                region.add(10, 11, 2, 2);
            }
        });
        for index in [0, 1, 2, 4] {
            assert_eq!(demand.pass(index).rectangles().len(), 2);
            assert_eq!(demand.pass(index).pixel_area(), 8, "pass {index}");
        }
        for index in [3, 5, 6] {
            assert!(demand.pass(index).is_empty(), "unneeded pass {index}");
        }
        demand.update(&frame, &plan, |_, target, _, region| {
            if target == Target::Part(1) {
                region.add(8, 9, 2, 3);
            }
        });
        assert_eq!(demand.pass(5).pixel_area(), 6);
        assert_eq!(demand.pass(6).pixel_area(), 6);
        assert_eq!(demand.surface_pixels(&frame, (16, 16)), 6);
        for index in 0..5 {
            assert!(demand.pass(index).is_empty(), "old generation {index}");
        }
    }
}

#[test]
fn surface_damage_unions_root_outputs_without_intermediates() {
    let frame = frame(vec![
        pass(Target::Scratch(0), true, None, 0),
        pass(Target::Part(0), true, Some(Source::Scratch(0)), 1),
        pass(Target::Part(1), true, None, 2),
    ]);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Err(Materialization::NoExecutor),
    );
    let mut demand = crate::render::composite::demand::Demand::default();
    demand.update(&frame, &plan, |_, _, _, region| region.add(2, 3, 4, 5));
    assert_eq!(demand.surface_pixels(&frame, (16, 16)), 20);
    demand.update(&frame, &plan, |_, _, _, _| {});
    assert_eq!(demand.surface_pixels(&frame, (16, 16)), 0);
}

#[test]
fn demand_expands_neighborhood_reads_and_tracks_destination_snapshots() {
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), true, Some(Source::Scratch(0)), 2),
    ]);
    frame.passes[2].backdrop_copy = Some([0, 0, 16, 16]);
    frame.instances[2].meta[1] = crate::render::instance::PAINT_BACKDROP;
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Err(Materialization::NoExecutor),
    );
    assert!(plan.loads[2].is_none());
    assert_eq!(
        plan.backdrops[2]
            .as_ref()
            .expect("destination snapshot")
            .writer,
        Some(0)
    );
    let mut demand = crate::render::composite::demand::Demand::default();
    demand.update(&frame, &plan, |_, _, _, region| region.add(4, 5, 2, 3));
    assert_eq!(demand.pass(0).pixel_area(), 6);
    assert_eq!(demand.pass(1).pixel_area(), 256);
    assert_eq!(demand.pass(2).pixel_area(), 6);
    let mut changes = crate::render::composite::demand::Changes::default();
    changes.update(&frame, &plan, |index, region| {
        if index == 1 {
            region.add(4, 5, 2, 3);
        }
    });
    assert!(changes.pass(0).is_empty());
    assert_eq!(changes.pass(1).pixel_area(), 6);
    assert_eq!(changes.pass(2).pixel_area(), 256);
    changes.update(&frame, &plan, |index, region| {
        if index == 0 {
            region.add(4, 5, 2, 3);
        }
    });
    assert_eq!(changes.pass(2).pixel_area(), 6);
}

#[test]
fn cached_content_range_changes_propagate_through_nested_images() {
    use crate::render::present::ColorRange;
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Scratch(1), true, None, 2),
        pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ]);
    let mut cache = crate::render::composite::cache::Cache::default();
    let mut plan = ExecutionPlan::default();
    let format = formats(wgpu::TextureFormat::Rgba16Float);
    let executor = Err(Materialization::NoExecutor);
    assert!(cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::Standard
    );
    frame.passes[2].color_range = ColorRange::HighDynamicRange;
    assert!(!cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::HighDynamicRange
    );
    assert_eq!(
        plan.images[plan.targets[4].0].color_range,
        ColorRange::HighDynamicRange
    );
    frame.passes[2].color_range = ColorRange::WideGamut;
    assert!(!cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::WideGamut
    );
    frame.passes[2].ranges[0].gpu = Some(0);
    assert!(cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::WideGamut
    );
    frame.passes[2].ranges[0].pipeline = PipelineKind::Effect {
        id: 0,
        replace: false,
    };
    assert!(cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::HighDynamicRange
    );
    frame.passes[2].ranges[0].pipeline = PipelineKind::SrcOver;
    assert!(cache.update(&mut plan, &frame, format, executor));
    // Replace and SrcOver share the lifetime key, but not the range policy.
    frame.passes[2].ranges[0].pipeline = PipelineKind::Replace;
    assert!(!cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::HighDynamicRange
    );
    frame.passes[2].ranges[0].pipeline = PipelineKind::SrcOver;
    assert!(!cache.update(&mut plan, &frame, format, executor));
    assert_eq!(
        plan.images[plan.targets[3].0].color_range,
        ColorRange::WideGamut
    );
}

#[test]
fn content_storage_reuses_only_dead_images_of_the_same_format() {
    use crate::render::present::ColorRange;
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
        pass(Target::Scratch(0), true, None, 5),
        pass(Target::Scratch(1), true, None, 6),
        pass(Target::Scratch(0), false, Some(Source::Scratch(1)), 7),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 8),
    ]);
    frame.passes[3].color_range = ColorRange::HighDynamicRange;
    let formats = Formats {
        content: true,
        ..formats(wgpu::TextureFormat::Rgba16Float)
    };
    let mut plan = ExecutionPlan::build(&frame, formats, Err(Materialization::NoExecutor));
    let slot =
        |plan: &ExecutionPlan, index: usize| plan.images[plan.targets[index].0].backing.unwrap();
    assert_eq!(slot(&plan, 1), slot(&plan, 5));
    assert_ne!(slot(&plan, 1), slot(&plan, 3));
    assert_ne!(slot(&plan, 5), slot(&plan, 6));
    assert_eq!(plan.scratch.len(), 3);
    assert_eq!(
        plan.scratch[slot(&plan, 1)].format,
        wgpu::TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(
        plan.scratch[slot(&plan, 3)].format,
        wgpu::TextureFormat::Rgba16Float
    );
    assert_eq!(plan.scratch_slot(4, Target::Scratch(0)), slot(&plan, 3));
    frame.passes[1].color_range = ColorRange::HighDynamicRange;
    plan.update_placement(&frame, formats, Err(Materialization::NoExecutor));
    assert_eq!(slot(&plan, 1), slot(&plan, 3));
    assert_eq!(
        plan.scratch[slot(&plan, 1)].format,
        wgpu::TextureFormat::Rgba16Float
    );

    let plan = ExecutionPlan::build(&frame, formats, Ok(limits(4)));
    assert!(plan.scratch.is_empty());
    assert!(
        plan.images
            .iter()
            .filter(|image| matches!(image.target, Target::Scratch(_)))
            .all(|image| image.storage == Storage::OnChip && image.backing.is_none())
    );
}

/// An image a non-`Normal` blend composite reads keeps float storage
/// under compact content storage, while a `Normal` composite's input
/// stays compact (#3458). The blend mode is part of the cached structure,
/// so changing it replans the storage.
#[test]
fn blend_composite_inputs_keep_float_storage() {
    use crate::render::instance::{BLEND_CODE_SHIFT, blend_code};
    let mut frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(1), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(1)), 4),
    ]);
    frame.instances[4].meta[3] |= blend_code(cherenkov::BlendMode::PlusLighter) << BLEND_CODE_SHIFT;
    frame.passes[4].ranges[0].pipeline = PipelineKind::Replace;
    let formats = Formats {
        content: true,
        ..formats(wgpu::TextureFormat::Rgba16Float)
    };
    let executor = Err(Materialization::NoExecutor);
    let format = |plan: &ExecutionPlan, index: usize| {
        let slot = plan.images[plan.targets[index].0]
            .backing
            .expect("a materialized scratch has backing");
        plan.scratch[slot].format
    };
    let mut cache = crate::render::composite::cache::Cache::default();
    let mut plan = ExecutionPlan::default();
    assert!(cache.update(&mut plan, &frame, formats, executor));
    assert_eq!(format(&plan, 1), wgpu::TextureFormat::Rgba8UnormSrgb);
    assert_eq!(format(&plan, 3), wgpu::TextureFormat::Rgba16Float);

    frame.instances[4].meta[3] &= !(0xff << BLEND_CODE_SHIFT);
    frame.passes[4].ranges[0].pipeline = PipelineKind::SrcOver;
    assert!(cache.update(&mut plan, &frame, formats, executor));
    assert_eq!(format(&plan, 3), wgpu::TextureFormat::Rgba8UnormSrgb);
}

#[test]
fn demand_propagates_persistent_overwrites_forward_to_later_passes() {
    use cherenkov::BlendSpace;

    use crate::render::composite::demand::Demand;
    use crate::render::filter::FilterKey;
    use crate::render::lower::{Capture, Resolve};

    let build = |resolve: Option<Resolve>| {
        let backdrop = Target::Backdrop {
            group: 0,
            region: 0,
        };
        let mut passes = vec![
            pass(Target::Part(0), true, None, 0),
            pass(backdrop, false, None, 1),
            pass(
                Target::Part(0),
                false,
                Some(Source::Backdrop {
                    group: 0,
                    region: 0,
                }),
                2,
            ),
            pass(Target::Scratch(0), true, None, 3),
            pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
        ];
        passes[1].region = [0, 0, 16, 6];
        passes[1].capture = Some(Capture {
            group: 0,
            region: 0,
            copy_from: Target::Part(0),
            resolve,
            levels: 1,
        });
        passes[3].region = [0, 10, 16, 6];
        let mut frame = frame(passes);
        frame.filters.push((1, FilterKey::Layer(0)));
        // Bound the composite quads to their source regions so `corresponds`
        // keeps pass 4's read of Scratch(0) local rather than whole-image.
        frame.instances[2].bounds = [0.0, 0.0, 16.0, 6.0];
        frame.instances[4].bounds = [0.0, 10.0, 16.0, 16.0];
        set_grad_xy(&mut frame, 4, 0.0, 10.0);
        frame
    };

    // Unscaled clipped backdrop filter: pass 1 expands pass 0 to [0, 0, 16, 6]
    // (96 px). Later writers of Part(0) (passes 2 and 4) must also cover that
    // 96 px overwrite, while the disjoint bottom scratch (pass 3) stays empty.
    let frame = build(None);
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Err(Materialization::NoExecutor),
    );
    let mut demand = Demand::default();
    demand.update(&frame, &plan, |_, _, _, region| region.add(1, 1, 3, 3));
    assert_eq!(demand.pass(0).pixel_area(), 96);
    assert_eq!(demand.pass(1).pixel_area(), 96);
    assert_eq!(demand.pass(2).pixel_area(), 96);
    assert!(demand.pass(3).is_empty());
    assert_eq!(demand.pass(4).pixel_area(), 96);

    // Scaled capture: pass 1 demands the entire Part(0) (256 px) from pass 0.
    // Forward overwrite propagation grows passes 2 and 4 to 256 px, and the
    // next backward iteration pulls pass 3 (96 px) in so pass 4's scratch
    // input is populated before compositing.
    let frame = build(Some(Resolve {
        scale: 0.5,
        space: BlendSpace::Linear,
        device: [0, 0, 16, 6],
        extent: [16, 16],
    }));
    let plan = ExecutionPlan::build(
        &frame,
        formats(wgpu::TextureFormat::Rgba16Float),
        Err(Materialization::NoExecutor),
    );
    demand.update(&frame, &plan, |_, _, _, region| region.add(1, 1, 3, 3));
    assert_eq!(demand.pass(0).pixel_area(), 256);
    assert_eq!(demand.pass(1).pixel_area(), 96);
    assert_eq!(demand.pass(2).pixel_area(), 256);
    assert_eq!(demand.pass(3).pixel_area(), 96);
    assert_eq!(demand.pass(4).pixel_area(), 256);
}

fn by_region_limits(slots: u8) -> Limits {
    Limits {
        slots,
        format: wgpu::TextureFormat::Rgba16Float,
        ordering: Ordering::LocalReadByRegion,
    }
}

#[test]
fn by_region_inserts_raw_barrier_between_producer_and_consumer() {
    use crate::render::composition::{self, AttachmentBytes};

    let format = wgpu::TextureFormat::Rgba16Float;
    let frame = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
    ]);
    let plan = ExecutionPlan::build(&frame, formats(format), Ok(by_region_limits(4)));
    assert_eq!(plan.materialization(1), None);
    let epoch = plan
        .epoch_at(0)
        .expect("epoch forms under LocalReadByRegion");
    assert_eq!(epoch.passes, 0..3);
    let schedule = epoch
        .by_region
        .as_ref()
        .expect("by-region schedule present");
    // Steps: pass 0 draw (slot 0), pass 1 draw (slot 1), [RAW] pass 2 composite (slot 0).
    assert_eq!(schedule.steps.len(), 3);
    assert_eq!(schedule.steps[0].barrier, ByRegionBarrier::NONE);
    assert_eq!(schedule.steps[1].barrier, ByRegionBarrier::NONE);
    assert_eq!(
        schedule.steps[2].barrier,
        ByRegionBarrier {
            raw: true,
            war: false,
        }
    );
    assert_eq!(schedule.barriers, 1);
    assert_eq!(schedule.raw_barriers, 1);
    assert_eq!(schedule.war_barriers, 0);
    assert_eq!(
        ByRegionBarrier::NONE
            .merge(ByRegionBarrier {
                raw: true,
                war: false,
            })
            .merge(ByRegionBarrier {
                raw: false,
                war: true,
            }),
        ByRegionBarrier {
            raw: true,
            war: true,
        }
    );

    let report = composition::frame_report(
        1,
        0,
        &frame,
        &plan,
        AttachmentBytes::default(),
        Vec::new(),
        256,
    );
    assert_eq!(report.traffic.barriers, 1);
}

#[test]
fn by_region_batches_disjoint_slot_reuse_without_war_and_barriers_overlapping() {
    let format = wgpu::TextureFormat::Rgba16Float;
    // Two adjacent scratch generations writing disjoint left/right halves of a 16x16 part.
    let mut passes = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ];
    passes[1].region = [0, 0, 8, 16];
    passes[3].region = [8, 0, 8, 16];
    let mut f = frame(passes);
    f.instances[1].bounds = [0.0, 0.0, 8.0, 16.0];
    f.instances[2].bounds = [0.0, 0.0, 8.0, 16.0];
    set_grad_xy(&mut f, 2, 0.0, 0.0);
    f.instances[3].bounds = [8.0, 0.0, 16.0, 16.0];
    f.instances[4].bounds = [8.0, 0.0, 16.0, 16.0];
    set_grad_xy(&mut f, 4, 8.0, 0.0);

    let plan = ExecutionPlan::build(&f, formats(format), Ok(by_region_limits(4)));
    let epoch = plan.epoch_at(0).expect("disjoint generations coalesce");
    assert_eq!(epoch.passes, 0..5);
    let schedule = epoch.by_region.as_ref().expect("by-region schedule");
    // Steps: pass 0 draw, pass 1 draw, [RAW] pass 2 draw, pass 3 clear (disjoint -> no WAR!),
    // pass 3 draw, [RAW] pass 4 draw.
    assert_eq!(schedule.war_barriers, 0);
    assert_eq!(schedule.raw_barriers, 2);
    assert_eq!(schedule.barriers, 2);

    // Now move generation 2 to overlap generation 1 on slot 1 -> WAR barrier appears
    // before generation 2's slot-reuse clear.
    f.passes[3].region = [4, 0, 12, 16];
    f.instances[3].bounds = [4.0, 0.0, 16.0, 16.0];
    f.instances[4].bounds = [4.0, 0.0, 16.0, 16.0];
    set_grad_xy(&mut f, 4, 4.0, 0.0);
    let plan = ExecutionPlan::build(&f, formats(format), Ok(by_region_limits(4)));
    let epoch = plan.epoch_at(0).expect("overlapping generations coalesce");
    let schedule = epoch.by_region.as_ref().expect("by-region schedule");
    assert_eq!(schedule.war_barriers, 1);
    assert_eq!(schedule.raw_barriers, 2);
    assert_eq!(schedule.barriers, 3);
    let clear_step = schedule
        .steps
        .iter()
        .find(|s| s.kind == TileStepKind::Clear)
        .expect("reused slot clears before generation 2");
    assert_eq!(
        clear_step.barrier,
        ByRegionBarrier {
            raw: false,
            war: true,
        }
    );
}

#[test]
fn by_region_respects_conservative_aa_footprint_for_analytic_shapes() {
    use crate::render::instance::KIND_FILL;

    let format = wgpu::TextureFormat::Rgba16Float;
    let mut passes = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), true, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ];
    passes[1].region = [0, 0, 8, 16];
    passes[3].region = [8, 0, 8, 16];
    let mut f = frame(passes);
    // Pass 1 reads/writes [0..8, 0..16]; pass 3 draws a KIND_FILL touching x=8
    // inside a wider pass region [0..16, 0..16] so its 1 px AA guard band reaches
    // column 7 and overlaps pass 2's read of slot 1.
    f.passes[3].region = [0, 0, 16, 16];
    f.instances[1].bounds = [0.0, 0.0, 8.0, 16.0];
    f.instances[2].bounds = [0.0, 0.0, 8.0, 16.0];
    set_grad_xy(&mut f, 2, 0.0, 0.0);
    f.instances[3] = Instance::new(KIND_FILL);
    f.instances[3].affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    f.instances[3].bounds = [8.0, 0.0, 16.0, 16.0];
    f.instances[4].bounds = [8.0, 0.0, 16.0, 16.0];
    set_grad_xy(&mut f, 4, 0.0, 0.0);

    // Clear region of pass 3 is [0, 0, 16, 16] so test AA overlap on a separate
    // non-begin pass writing slot 1 (no slot-reuse clear) after pass 2 read [0..8].
    let mut passes2 = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), false, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ];
    passes2[1].region = [0, 0, 16, 16];
    passes2[3].region = [0, 0, 16, 16];
    let mut f2 = frame(passes2);
    f2.instances[1].bounds = [0.0, 0.0, 8.0, 16.0];
    f2.instances[2].bounds = [0.0, 0.0, 8.0, 16.0];
    f2.instances[3] = Instance::new(KIND_FILL);
    f2.instances[3].affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    f2.instances[3].bounds = [8.0, 0.0, 16.0, 16.0];
    f2.instances[4].bounds = [8.0, 0.0, 16.0, 16.0];

    let plan = ExecutionPlan::build(&f2, formats(format), Ok(by_region_limits(4)));
    let schedule = plan
        .epoch_at(0)
        .expect("epoch forms")
        .by_region
        .as_ref()
        .expect("schedule");
    // Touching KIND_FILL at x=8 has conservative AA footprint [7..16], which
    // overlaps pass 2's read [0..8] -> WAR barrier emitted before pass 3.
    assert_eq!(schedule.war_barriers, 1);

    // Moving the KIND_FILL to x=9 gives conservative AA footprint [8..16],
    // disjoint from [0..8] -> no WAR barrier.
    f2.instances[3].bounds = [9.0, 0.0, 16.0, 16.0];
    let plan = ExecutionPlan::build(&f2, formats(format), Ok(by_region_limits(4)));
    let schedule = plan
        .epoch_at(0)
        .expect("epoch forms")
        .by_region
        .as_ref()
        .expect("schedule");
    assert_eq!(schedule.war_barriers, 0);
}

#[test]
fn by_region_splits_self_overlapping_draw_reading_target_and_rejects_excessive_barrier_cost() {
    let format = wgpu::TextureFormat::Rgba16Float;
    // Pass 1 opens Scratch(0); Pass 2 reads Scratch(0) into Scratch(0) with 3 instances
    // (0 and 1 disjoint, 2 overlapping both); Pass 3 composites Scratch(0) onto Part(0).
    let mut p0 = pass(Target::Part(0), true, None, 0);
    let mut p1 = pass(Target::Scratch(0), true, None, 1);
    let mut p2 = pass(Target::Scratch(0), false, Some(Source::Scratch(0)), 2);
    let mut p3 = pass(Target::Part(0), false, Some(Source::Scratch(0)), 5);
    p0.region = [0, 0, 64, 64];
    p1.region = [0, 0, 64, 64];
    p2.region = [0, 0, 64, 64];
    p3.region = [0, 0, 64, 64];
    p2.ranges[0].instances = 2..5;

    let mut f = Frame::default();
    let span = |bounds: [f32; 4], textured: bool| {
        let mut inst = Instance::new(KIND_SPAN);
        inst.bounds = bounds;
        if textured {
            inst.meta[1] = PAINT_TEXTURE;
        }
        inst
    };
    f.instances = vec![
        span([0.0, 0.0, 64.0, 64.0], false),
        span([0.0, 0.0, 64.0, 64.0], false),
        // Pass 2 instances: 2 & 3 disjoint, 4 overlaps both.
        span([0.0, 0.0, 32.0, 64.0], true),
        span([32.0, 0.0, 64.0, 64.0], true),
        span([16.0, 0.0, 48.0, 64.0], true),
        span([0.0, 0.0, 64.0, 64.0], true),
    ]
    .into();
    f.passes = vec![p0, p1, p2, p3];

    // 64×64 f16 scratch saves ~98 KiB DRAM traffic, easily paying for 3 barriers.
    let plan = ExecutionPlan::build(&f, formats(format), Ok(by_region_limits(4)));
    assert_eq!(plan.materialization(1), None);
    let epoch = plan.epoch_at(0).expect("large epoch admitted");
    let schedule = epoch.by_region.as_ref().expect("schedule");
    let pass2_steps: Vec<_> = schedule
        .steps
        .iter()
        .filter(|s| epoch.ops[s.op].pass == 2)
        .collect();
    assert_eq!(
        pass2_steps.len(),
        2,
        "overlapping instance splits draw in two"
    );
    assert_eq!(
        pass2_steps[0].kind,
        TileStepKind::Draw {
            range: 0,
            instances: 2..4,
        }
    );
    assert_eq!(
        pass2_steps[1].kind,
        TileStepKind::Draw {
            range: 0,
            instances: 4..5,
        }
    );
    assert_eq!(
        pass2_steps[1].barrier,
        ByRegionBarrier {
            raw: true,
            war: true,
        }
    );

    // Shrink the intermediate to 8×8 and stack 4 overlapping self-reading instances:
    // barrier cost exceeds saved traffic + pass switch, so the planner attributes
    // `Materialization::BarrierCost` and leaves the epoch portable.
    let mut small = f;
    for pass in &mut small.passes {
        pass.region = [0, 0, 8, 8];
    }
    small.instances = vec![
        span([0.0, 0.0, 8.0, 8.0], false),
        span([0.0, 0.0, 8.0, 8.0], false),
        span([0.0, 0.0, 8.0, 8.0], true),
        span([0.0, 0.0, 8.0, 8.0], true),
        span([0.0, 0.0, 8.0, 8.0], true),
        span([0.0, 0.0, 8.0, 8.0], true),
        span([0.0, 0.0, 8.0, 8.0], true),
    ]
    .into();
    small.passes[2].ranges[0].instances = 2..6;
    small.passes[3].ranges[0].instances = 6..7;
    let plan = ExecutionPlan::build(&small, formats(format), Ok(by_region_limits(4)));
    assert!(plan.epoch_at(0).is_none());
    assert!(plan.epoch_at(1).is_none());
    assert_eq!(plan.materialization(1), Some(Materialization::BarrierCost));
}

#[test]
fn by_region_cache_replans_when_instance_geometry_moves() {
    let format = wgpu::TextureFormat::Rgba16Float;
    let mut passes = vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Scratch(0), false, None, 3),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 4),
    ];
    passes[1].region = [0, 0, 16, 16];
    passes[3].region = [0, 0, 16, 16];
    let mut f = frame(passes);
    f.instances[1].bounds = [0.0, 0.0, 8.0, 16.0];
    f.instances[2].bounds = [0.0, 0.0, 8.0, 16.0];
    f.instances[3].bounds = [8.0, 0.0, 16.0, 16.0];
    f.instances[4].bounds = [8.0, 0.0, 16.0, 16.0];

    let mut cache = crate::render::composite::cache::Cache::default();
    let mut plan = ExecutionPlan::default();
    assert!(cache.update(&mut plan, &f, formats(format), Ok(by_region_limits(4))));
    assert_eq!(
        plan.epoch_at(0)
            .unwrap()
            .by_region
            .as_ref()
            .unwrap()
            .war_barriers,
        0
    );

    // Move non-source instance 3 to overlap pass 2's read: structural lifetimes
    // stay cached (`changed == false`), but placement replans and inserts the WAR barrier.
    f.instances[3].bounds = [4.0, 0.0, 16.0, 16.0];
    assert!(!cache.update(&mut plan, &f, formats(format), Ok(by_region_limits(4))));
    assert_eq!(
        plan.epoch_at(0)
            .unwrap()
            .by_region
            .as_ref()
            .unwrap()
            .war_barriers,
        1
    );
}

#[test]
fn output_pass_fusion_absorbs_leading_intervening_and_trailing_part_passes() {
    let format = wgpu::TextureFormat::Rgba16Float;
    // Pass 0: Part(0) clear (leading)
    // Pass 1..3: Scratch(0) -> Part(0)
    // Pass 3: Part(0) load (intervening plain draw)
    // Pass 4..6: Scratch(0) -> Part(0)
    // Pass 6: Part(0) load (trailing plain draw)
    let f = frame(vec![
        pass(Target::Part(0), true, None, 0),
        pass(Target::Scratch(0), true, None, 1),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 2),
        pass(Target::Part(0), false, None, 3),
        pass(Target::Scratch(0), true, None, 4),
        pass(Target::Part(0), false, Some(Source::Scratch(0)), 5),
        pass(Target::Part(0), false, None, 6),
    ]);
    for ord in [Ordering::PerPixel, Ordering::LocalReadByRegion] {
        let lim = Limits {
            slots: 4,
            format,
            ordering: ord,
        };
        let plan = ExecutionPlan::build(&f, formats(format), Ok(lim));
        assert_eq!(plan.epochs().count(), 1, "all 7 passes fuse under {ord:?}");
        let epoch = plan.epoch_at(0).expect("fused epoch starts at pass 0");
        assert_eq!(epoch.passes, 0..7);
        assert_eq!(epoch.slots, 2);
        for p in 0..7 {
            assert!(plan.contains_native_pass(p));
        }
        assert_eq!(epoch.ops[0].pass, 0);
        assert_eq!(epoch.ops[0].target, 0);
        assert!(epoch.ops[0].begin);
        assert_eq!(epoch.ops[3].pass, 3);
        assert_eq!(epoch.ops[3].target, 0);
        assert!(!epoch.ops[3].begin);
        assert_eq!(epoch.ops[6].pass, 6);
        assert_eq!(epoch.ops[6].target, 0);
        assert!(!epoch.ops[6].begin);
    }
}

#[test]
fn output_pass_fusion_preserves_dense_coverage_order_pass() {
    let format = wgpu::TextureFormat::Rgba16Float;
    // Pass 0 has 65 plain SrcOver+Simple fills (> DENSE_COVERAGE_INSTANCE_THRESHOLD),
    // so it keeps its portable coverage-order depth prepass while epoch 1..3 still forms.
    let mut p0 = pass(Target::Part(0), true, None, 0);
    p0.ranges[0].variant = ShaderVariant::Simple;
    p0.ranges[0].instances = 0..65;
    let p1 = pass(Target::Scratch(0), true, None, 65);
    let p2 = pass(Target::Part(0), false, Some(Source::Scratch(0)), 66);
    let mut f = Frame::default();
    for _ in 0..65 {
        f.instances.push(Instance::new(KIND_SPAN));
    }
    f.instances.push(Instance::new(KIND_SPAN));
    let mut comp = Instance::new(KIND_SPAN);
    comp.meta[1] = PAINT_TEXTURE;
    f.instances.push(comp);
    f.passes = vec![p0, p1, p2];

    let plan = ExecutionPlan::build(&f, formats(format), Ok(limits(4)));
    assert!(!plan.contains_native_pass(0));
    let epoch = plan.epoch_at(1).expect("epoch still starts at pass 1");
    assert_eq!(epoch.passes, 1..3);
}
