use super::*;
use crate::render::{
    instance::{KIND_SPAN, Shape, affine},
    lower::{DrawRange, Pass, PipelineKind, ShaderVariant},
};

fn frame(items: &[(usize, f32)]) -> Frame {
    let mut frame = Frame::default();
    let layer = cherenkov::SurfaceTree::new().root();
    for &(op, x) in items {
        let start = frame.instances.len();
        frame.command_sources.push(CommandSource {
            commands: frame.commands.len()..frame.commands.len() + 1,
            instances: start..start + 1,
            first_op: op,
            root: Target::Part(0),
            layer,
            mask_epoch: None,
        });
        let mut instance = Instance::new(KIND_SPAN);
        instance.bounds = [x, 10.0, x + 10.0, 20.0];
        instance.color = [1.0; 4];
        frame.instances.push(instance);
        frame.commands.push(Command {
            instances_end: start + 1,
            revision: 1,
            bounds: UNSET_BOUNDS,
            first_sig: None,
        });
    }
    frame.passes.push(Pass {
        target: Target::Part(0),
        clear: Some([0.0; 4]),
        ranges: vec![DrawRange {
            source: None,
            image: None,
            mask: None,
            pipeline: PipelineKind::SrcOver,
            variant: ShaderVariant::Simple,
            instances: 0..u32::try_from(items.len()).expect("small test scene"),
            gpu: None,
        }],
        space: cherenkov::BlendSpace::Linear,
        color_range: crate::render::present::ColorRange::Standard,
        region: [0, 0, 100, 100],
        backdrop_copy: None,
        capture: None,
        tier_ranges: [Range::default(), Range::default()],
        has_opaque_interior: true,
        has_analytic_path: false,
        vertex_flags: 0,
        hoisted_waves: Vec::new(),
    });
    frame
}

fn contains(commands: &Commands, x: u32, y: u32) -> bool {
    commands.regions[0]
        .rectangles()
        .iter()
        .any(|r| (r.x0()..r.x1()).contains(&x) && (r.y0()..r.y1()).contains(&y))
}

#[test]
fn replacement_storage_invalidates_only_its_target_until_submission() {
    let mut scene = frame(&[]);
    let mut other = frame(&[]).passes.remove(0);
    other.target = Target::Part(1);
    scene.passes.push(other);
    let mut history = Commands::default();
    history.update(&scene);
    history.submitted();
    history.forget_target(Target::Part(1));
    for _ in 0..2 {
        history.update(&scene);
        assert!(history.pass(0).is_empty(), "unreplaced storage survives");
        assert!(
            history.pass(1).is_full(),
            "even empty storage needs its clear"
        );
    }
    history.submitted();
    history.update(&scene);
    assert_eq!(history.pixels(), 0);
}

#[test]
fn independent_pass_insertion_and_removal_preserve_command_history() {
    let mut scene = frame(&[(0, 10.0), (1, 70.0)]);
    let mut history = Commands::default();
    history.update(&scene);
    history.submitted();
    let mut added = frame(&[]).passes.remove(0);
    added.target = Target::Part(1);
    added.ranges.clear();
    scene.passes.insert(0, added);
    history.update(&scene);
    assert!(history.pass(0).is_full());
    assert!(
        history.pass(1).is_empty(),
        "pass index is not content identity"
    );
    scene.instances[0].bounds = [20.0, 10.0, 30.0, 20.0];
    history.update(&scene);
    assert_eq!(history.pass(1).pixel_area(), 264);
    history.submitted();
    scene.passes.remove(0);
    history.update(&scene);
    assert!(history.pass(0).is_empty());
    // Removing a command at the same time as its pass index changes still
    // clears the command's last submitted pixels on the surviving target.
    scene.commands.truncate(1);
    scene.command_sources.truncate(1);
    scene.instances.truncate(1);
    scene.passes[0].ranges[0].instances = 0..1;
    history.update(&scene);
    assert_eq!(history.pass(0).pixel_area(), 144);
    assert!(contains(&history, 70, 10));
}

#[test]
fn topology_changes_rebuild_dependent_and_repeated_writes() {
    let mut scene = frame(&[]);
    scene.passes[0].ranges[0].source = Some(crate::render::lower::Source::Scratch(0));
    let mut history = Commands::default();
    history.update(&scene);
    history.submitted();
    let mut added = frame(&[]).passes.remove(0);
    added.target = Target::Part(1);
    scene.passes.push(added);
    history.update(&scene);
    assert!(
        history.pass(0).is_full(),
        "producer order needs reevaluation"
    );
    history.submitted();
    scene.passes[0].ranges[0].source = None;
    history.update(&scene);
    history.submitted();
    scene.passes.push(scene.passes[0].clone());
    history.update(&scene);
    assert!(history.pass(0).is_full());
    assert!(history.pass(2).is_full());
    assert!(
        history.pass(1).is_empty(),
        "independent target remains retained"
    );
}

#[test]
fn scratch_storage_is_not_retained_across_topology_changes() {
    let mut scene = frame(&[]);
    scene.passes[0].target = Target::Scratch(0);
    let mut history = Commands::default();
    history.update(&scene);
    history.submitted();
    scene.passes.insert(0, frame(&[]).passes.remove(0));
    history.update(&scene);
    assert!(
        history.pass(1).is_full(),
        "scratch allocation belongs to the new plan"
    );
}

#[test]
fn movement_and_removal_keep_last_submitted_footprints() {
    let mut history = Commands::default();
    history.update(&frame(&[(0, 10.0)]));
    history.submitted();
    history.update(&frame(&[(0, 10.0)]));
    assert_eq!(history.pixels(), 0);
    history.update(&frame(&[(0, 40.0)]));
    assert_eq!(history.pixels(), 288);
    assert!(!contains(&history, 30, 10));
    assert!(contains(&history, 10, 10) && contains(&history, 40, 10));
    // A preparation that never reached the queue is not the old picture.
    history.update(&frame(&[(0, 60.0)]));
    assert!(contains(&history, 10, 10) && contains(&history, 60, 10));
    assert_eq!(history.pixels(), 288); // only the submitted and prepared footprints
    assert!(!contains(&history, 40, 10));
    history.submitted();
    history.submitted();
    history.update(&frame(&[]));
    assert_eq!(history.pixels(), 144);
    assert!(contains(&history, 60, 10));
    history.submitted();
    history.update(&frame(&[]));
    assert_eq!(history.pixels(), 0);
    history.forget();
    history.update(&frame(&[]));
    assert!(
        history.pass(0).is_full(),
        "replacement attachment must initialize even an empty scene"
    );
}

#[test]
fn insertion_preserves_survivors_but_reordering_invalidates_overlap() {
    let mut history = Commands::default();
    history.update(&frame(&[(1, 10.0), (2, 40.0)]));
    history.submitted();
    history.update(&frame(&[(0, 70.0), (1, 10.0), (2, 40.0)]));
    assert_eq!(history.pixels(), 144);
    assert!(contains(&history, 70, 10));
    assert!(!contains(&history, 10, 10));
    history.submitted();
    history.update(&frame(&[(0, 70.0), (2, 40.0), (1, 10.0)]));
    assert!(history.regions[0].is_full());
}

#[test]
fn same_bounds_clipping_and_replaced_geometry_are_changes() {
    use super::super::instance::push_clip_stops;

    let mut scene = frame(&[(0, 10.0)]);
    let mut history = Commands::default();
    scene.instances[0].meta[3] |= FLAG_HAS_CLIP << 24;
    let clip_inv = affine(Affine::translate((-15.0, -15.0)));
    let mut clip = Shape::rect([5.0, 5.0]);
    let idx = push_clip_stops(&mut scene.stops, clip_inv, clip);
    scene.instances[0].set_clip_stop(idx);
    history.update(&scene);
    history.submitted();
    scene.instances[0].meta[2] = 17; // rebased gradient allocation alone changes no paint
    history.update(&scene);
    assert_eq!(history.pixels(), 0);
    clip.radii = [3.0; 4];
    clip.exponent = 2.0;
    let idx2 = push_clip_stops(&mut scene.stops, clip_inv, clip);
    scene.instances[0].set_clip_stop(idx2);
    history.update(&scene);
    assert_eq!(history.pixels(), 144);
    history.submitted();
    scene.commands[0].revision += 1; // new path can have the same outer bounds
    history.update(&scene);
    assert_eq!(history.pixels(), 144);
}

#[test]
fn attachment_and_synthetic_changes_keep_the_submitted_baseline() {
    let mut scene = frame(&[(0, 10.0)]);
    let mut history = Commands::default();
    history.update(&scene);
    history.submitted();
    scene.passes[0].clear = Some([0.5; 4]);
    history.update(&scene);
    assert!(history.pass(0).is_full(), "background color changed");
    scene.passes[0].clear = Some([0.0; 4]);
    history.update(&scene);
    assert!(
        history.pass(0).is_empty(),
        "abandoned clear never became the baseline"
    );
    scene.commands.clear(); // this draw is now a synthetic composite
    scene.command_sources.clear();
    history.update(&scene);
    history.submitted();
    scene.instances[0].color[3] = 0.5;
    history.update(&scene);
    assert!(history.pass(0).is_full(), "composite opacity changed");
    history.submitted();
    history.update(&scene);
    assert!(history.pass(0).is_empty());
    scene.shadows.push((
        0,
        crate::render::shadow::Parameters {
            transform: Affine::IDENTITY,
            sigma: 2.0,
            spread: 1.0,
        },
    ));
    history.update(&scene);
    assert!(history.pass(0).is_full(), "shadow added");
    history.submitted();
    scene.shadows[0].1.sigma = 3.0;
    history.update(&scene);
    assert!(history.pass(0).is_full(), "shadow sampling radius changed");
}

#[test]
fn resource_versions_and_animated_ranges_are_local() {
    let scene = frame(&[(0, 10.0), (1, 70.0)]);
    let mut history = Commands::default();
    history.update_resources(&scene, |_| 1);
    history.submitted();
    history.update_resources(&scene, |_| 1);
    assert!(history.pass(0).is_empty());
    history.update_resources(&scene, |_| 2);
    assert_eq!(
        history.pixels(),
        288,
        "new external frame damages its two changed commands"
    );
    history.submitted();
    history.update_resources(&scene, |_| 2);
    let mut range = scene.passes[0].ranges[0].clone();
    range.instances = 0..1;
    history.invalidate_range(&scene, 0, &range);
    assert_eq!(
        history.pixels(),
        144,
        "animated paint updates only its draw"
    );
    history.invalidate_pass(&scene, 0);
    assert!(
        history.pass(0).is_full(),
        "filter can affect its entire output"
    );
}

#[test]
fn scattered_changes_keep_one_bounded_redraw() {
    let mut history = Commands::default();
    let items: Vec<_> = (0_u16..2000)
        .map(|op| (usize::from(op), f32::from(op % 80)))
        .collect();
    let mut scene = frame(&items);
    history.update(&scene);
    history.submitted();
    for command in &mut scene.commands {
        command.revision += 1;
    }
    history.update(&scene);
    assert_eq!(history.pass(0).rectangles().len(), 1);
    assert_eq!(history.pixels(), 90 * 12);
    assert!(contains(&history, 0, 10) && contains(&history, 88, 19));
}

#[test]
fn non_overlapping_scattered_changes_stay_within_scissor_budget() {
    let mut history = Commands::default();
    let mut scene = frame(&[]);
    let layer = cherenkov::SurfaceTree::new().root();
    scene.passes[0].region = [0, 0, 1280, 960];
    for row in 0_u16..16 {
        for col in 0_u16..16 {
            let op = usize::from(row * 16 + col);
            let start = scene.instances.len();
            scene.command_sources.push(CommandSource {
                commands: scene.commands.len()..scene.commands.len() + 1,
                instances: start..start + 1,
                first_op: op,
                root: Target::Part(0),
                layer,
                mask_epoch: None,
            });
            let mut instance = Instance::new(KIND_SPAN);
            let x = f32::from(col * 72 + 8);
            let y = f32::from(row * 56 + 8);
            instance.bounds = [x, y, x + 8.0, y + 8.0];
            instance.color = [1.0; 4];
            scene.instances.push(instance);
            scene.commands.push(Command {
                instances_end: start + 1,
                revision: 1,
                bounds: UNSET_BOUNDS,
                first_sig: None,
            });
        }
    }
    scene.passes[0].ranges[0].instances =
        0..u32::try_from(scene.instances.len()).expect("grid test scene");
    history.update(&scene);
    history.submitted();
    for command in &mut scene.commands {
        command.revision += 1;
    }
    history.update(&scene);
    assert!(history.pass(0).rectangles().len() <= MAX_SCISSORS);
    assert!(contains(&history, 10, 10) && contains(&history, 15 * 72 + 10, 15 * 56 + 10));
}

#[test]
fn precomputed_command_bounds_match_instance_bounds_across_merge_join() {
    let mut history = Commands::default();
    let mut scene = frame(&[]);
    let layer = cherenkov::SurfaceTree::new().root();
    scene.passes[0].region = [0, 0, 256, 256];
    let mut inst0 = Instance::new(KIND_SPAN);
    inst0.bounds = [10.0, 20.0, 30.0, 40.0];
    inst0.color = [1.0; 4];
    let mut inst1 = Instance::new(KIND_SPAN);
    inst1.bounds = [100.0, 120.0, 140.0, 160.0];
    inst1.color = [1.0; 4];
    scene.instances.push(inst0);
    scene.instances.push(inst1);
    scene.commands.push(Command {
        instances_end: 1,
        revision: 1,
        bounds: inst0.bounds,
        first_sig: None,
    });
    scene.commands.push(Command {
        instances_end: 2,
        revision: 1,
        bounds: inst1.bounds,
        first_sig: None,
    });
    scene.command_sources.push(CommandSource {
        commands: 0..1,
        instances: 0..1,
        first_op: 0,
        root: Target::Part(0),
        layer,
        mask_epoch: None,
    });
    scene.command_sources.push(CommandSource {
        commands: 1..2,
        instances: 1..2,
        first_op: 1,
        root: Target::Part(0),
        layer,
        mask_epoch: None,
    });
    scene.passes[0].ranges[0].instances = 0..2;
    history.update(&scene);
    history.submitted();

    // Mutate only the second source's command revision and move its precomputed bounds.
    scene.commands[1].revision = 2;
    scene.commands[1].bounds = [110.0, 120.0, 150.0, 160.0];
    scene.instances[1].bounds = scene.commands[1].bounds;
    history.update(&scene);
    assert!(
        !contains(&history, 15, 25),
        "unchanged first source stays clean"
    );
    assert!(
        contains(&history, 102, 125),
        "old bounds of moved command damaged"
    );
    assert!(
        contains(&history, 145, 125),
        "new bounds of moved command damaged"
    );
}

#[test]
fn compact_glyph_signature_matches_instance_signature() {
    let bounds = [12.5, 34.25, 28.5, 58.25];
    let color = [0.2, 0.4, 0.6, 0.9];
    let entry_x = 123_u16;
    let entry_y = 456_u16;
    let mut inst = Instance::new(KIND_GLYPH);
    inst.bounds = bounds;
    inst.color = color;
    inst.uv = [f32::from(entry_x), f32::from(entry_y), 0.0, 0.0];
    inst.meta = [KIND_GLYPH, PAINT_SOLID, 0, 0];
    assert_eq!(
        compact_glyph_signature(bounds, [0.0, 0.0], color, entry_x, entry_y),
        instance_signature(&inst, &[])
    );
    let sub = [0.375_f32, 0.625_f32];
    inst.shape.half = sub;
    assert_eq!(
        compact_glyph_signature(bounds, sub, color, entry_x, entry_y),
        instance_signature(&inst, &[])
    );
}
