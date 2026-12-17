//! Allocation-lifetime gate tests (#169 A5): multi-surface frame growth,
//! atlas relocation, stale bind-group retirement and a repeated
//! small→big→small run with submissions in flight.

use cherenkov::Instant;
use cherenkov::{__engine_fn as split_fn, __engine_test as split_test, __engine_wait as wait};
use std::time::Duration;

use cherenkov::kurbo::{BezPath, Rect};
use cherenkov::{
    Bytes, Draw, Engine, FrameTime, Offscreen, OffscreenFormat, Pressure, WorkingColor,
};
use cherenkov_gpu::diag::{AllocEvent, EventKind, Sink};
use cherenkov_gpu::{Gpu, GpuConfig};
use cherenkov_oracle::F32Image;
use cherenkov_oracle::metrics::assert_images_match;

split_fn! {
fn diag_engine(sink: &Sink) -> Result<Engine<Gpu>, Box<dyn std::error::Error>> {
    Ok(wait!(Engine::<Gpu>::new(GpuConfig {
        alloc_diag: Some(sink.clone()),
        ..Default::default()
    }))?)
}
}

fn grows(events: &[AllocEvent], label: &'static str) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::Grow { label: l, new, .. } if l == label => Some(new),
            _ => None,
        })
        .collect()
}

fn bind_drops(events: &[AllocEvent]) -> Vec<(u64, &'static str)> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::BindGroups { dropped, reason } => Some((dropped, reason)),
            _ => None,
        })
        .collect()
}

/// `(x, y, w, h)` of every `write_texture` into the glyph atlas.
fn atlas_writes(events: &[AllocEvent]) -> Vec<(u32, u32, u32, u32)> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::Upload {
                label: "glyph atlas",
                rect: Some(rect),
                ..
            } => Some(rect),
            _ => None,
        })
        .collect()
}

/// The byte size of every glyph atlas storage the engine created.
fn atlas_creates(events: &[AllocEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::Create {
                label: "glyph atlas",
                bytes,
                ..
            } => Some(bytes),
            _ => None,
        })
        .collect()
}

/// Texels of every path cell committed into the glyph atlas.
fn atlas_cell_texels(events: &[AllocEvent]) -> u64 {
    events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::AtlasCell { rect: (_, _, w, h) } => Some(u64::from(w) * u64::from(h)),
            _ => None,
        })
        .sum()
}

/// A closed polygonal path whose first edge is a degenerate quadratic curve,
/// so the fills rasterize into atlas cells instead of taking the analytic rect
/// or convex-polygon fast paths while preserving the exact same geometry.
fn polygon(points: &[(f64, f64)]) -> BezPath {
    let mut path = BezPath::new();
    path.move_to(points[0]);
    if let Some(&second) = points.get(1) {
        let mid = (
            f64::midpoint(points[0].0, second.0),
            f64::midpoint(points[0].1, second.1),
        );
        path.quad_to(mid, second);
        for &p in &points[2..] {
            path.line_to(p);
        }
    }
    path.close_path();
    path
}

split_test! {
/// Two dirty surfaces grow the shared instance buffer exactly once in a
/// single frame — frame-wide sizing, never one grow per surface.
fn multi_surface_frame_grows_instances_once() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let a = wait!(engine.surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))?;
    let b = wait!(engine.surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))?;
    // 40 fills a side: 80 instances ≫ the 16-instance initial buffer.
    for surface in [&a, &b] {
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|r| {
                for i in 0..40 {
                    r.fill(
                        Rect::new(
                            f64::from(i) * 2.0,
                            0.0,
                            f64::from(i).mul_add(2.0, 60.0),
                            128.0,
                        ),
                        WorkingColor::new([0.2, 0.4, 0.6, 1.0]),
                    );
                }
            }));
        });
    }
    let _ = sink.take();
    let start = Instant::now();
    wait!(engine.render(FrameTime::unpresented_at(start)))?;
    let grown = grows(&sink.take(), "instances");
    assert_eq!(
        grown.len(),
        1,
        "two dirty surfaces grew `instances` {}×, not once: {grown:?}",
        grown.len()
    );
    // The same frame re-rendered keeps the grown buffer: no regrow.
    let _ = sink.take();
    wait!(engine.render(FrameTime::unpresented_at(start + Duration::from_millis(16))))?;
    assert_eq!(
        grows(&sink.take(), "instances").len(),
        0,
        "an unchanged second frame regrew `instances`"
    );
    Ok(())
}
}

split_test! {
/// New path cells grow the atlas without discarding existing coverage.
/// A surface outside that commit can subsequently redraw safely.
fn atlas_growth_preserves_coverage_and_commits() -> Result<(), Box<dyn std::error::Error>> {
    // Each sliver spans this many whole columns.
    const SLIVER: u32 = 480;
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let surface = wait!(engine.surface(Offscreen::new((512, 512), OffscreenFormat::LinearF16), || {}))?;
    let idle = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let additions = surface.layer();
    let ink = WorkingColor::new([0.8, 0.3, 0.1, 1.0]);
    // The triangles allocate the starting atlas. Keep the active one's
    // pixels below the slivers added in the next frame.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(polygon(&[(10.0, 490.0), (30.0, 490.0), (20.0, 508.0)]), ink);
        }));
        tx[surface.root()].push(&additions);
    });
    idle.update(|tx| {
        tx[idle.root()].content(idle.record(|r| {
            r.fill(polygon(&[(8.0, 8.0), (40.0, 8.0), (24.0, 48.0)]), ink);
        }));
    });
    let _ = sink.take();
    wait!(engine.render(FrameTime::now()))?;
    let start = match atlas_creates(&sink.take())[..] {
        [bytes] => bytes,
        ref other => panic!("the first cell must allocate one atlas: {other:?}"),
    };
    let original = wait!(surface.readback())?;
    let idle_original = wait!(idle.readback())?;
    // A sliver's top and bottom rows are half covered across all its
    // columns, so no band holding either row has a full column: each
    // sliver stores at least those two rows, `2 * SLIVER` texels, as
    // atlas cells. One more sliver than the starting atlas holds at
    // that floor overflows it; distinct positions keep the cells from
    // deduplicating.
    let count = u32::try_from(start.div_ceil(2 * u64::from(SLIVER)))? + 1;
    surface.update(|tx| {
        tx[&additions].content(surface.record(|r| {
            for i in 0..count {
                let x = f64::from(8 + i / 120);
                let y = f64::from(4 * (i % 120) + 8);
                let right = x + f64::from(SLIVER);
                r.fill(
                    polygon(&[(x, y + 0.5), (right, y + 0.5), (right, y + 2.5), (x, y + 2.5)]),
                    ink,
                );
            }
        }));
    });
    let _ = sink.take();
    wait!(engine.render(FrameTime::now()))?;
    let events = sink.take();
    // The atlas is R8: one byte per texel.
    let texels = atlas_cell_texels(&events);
    assert!(
        texels > start,
        "the slivers' committed cells ({texels} texels) must exceed the {start}-byte starting atlas"
    );
    let grown = grows(&events, "glyph atlas");
    assert!(
        grown.iter().any(|new| *new > start),
        "a fresh path set bigger than the atlas must grow it past {start} bytes: {grown:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::Grow { label: "glyph atlas", preserve, .. } if preserve > 0
    )), "growth discarded the completed coverage instead of moving it");
    let relocated = wait!(surface.readback())?;
    assert_images_match(
        &F32Image::from(original.crop(0..64, 488..512)),
        &F32Image::from(relocated.crop(0..64, 488..512)),
    );
    // Redraw the committed batch without changing its content: relocated
    // references must hit, with no new rasterization or atlas uploads.
    let _ = sink.take();
    surface.clear_color(WorkingColor::new([0.0; 4]));
    wait!(engine.render(FrameTime::now()))?;
    let redraw_events = sink.take();
    assert!(atlas_writes(&redraw_events).is_empty(), "a cached frame re-uploaded atlas cells");
    assert_eq!(engine.stats().paths_rasterized, 0, "relocated paths were rasterized again");
    // This surface did not participate in the grow. Its old shelf refs
    // must expire safely when it draws again with unchanged content.
    idle.clear_color(WorkingColor::new([0.0; 4]));
    wait!(engine.render(FrameTime::now()))?;
    assert!(engine.stats().frame.is_some(), "the idle surface did not redraw");
    let idle_redrawn = wait!(idle.readback())?;
    assert_images_match(
        &F32Image::from(idle_original),
        &F32Image::from(idle_redrawn),
    );
    Ok(())
}
}

split_test! {
/// A path cell wider than the live atlas edge grows the atlas even when
/// eviction has left a dead band tall enough for it: the reclaimed band
/// spans only the page's width, so placing the cell there would upload
/// past the texture's x extent and kill the render thread (#2396).
fn a_wide_cell_never_takes_a_dead_band() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    // The width the issue's window failed at: 1100 px.
    let surface =
        wait!(engine.surface(Offscreen::new((1100, 240), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(WorkingColor::new([0.0, 0.0, 0.0, 1.0]));
    let ink = WorkingColor::new([0.8, 0.3, 0.1, 1.0]);
    // Frame 1 stacks three shelves on the 1024 atlas: a class-8 strip
    // shelf at the origin (the box's fractional top and bottom rows), a
    // class-24 shelf (the tall triangle's single cell) and a class-16
    // shelf (the short triangle). Only the last touches the layout's
    // frontier, so evicting either of the others leaves a dead band,
    // not virgin rows.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                polygon(&[(10.0, 10.5), (60.0, 10.5), (60.0, 30.5), (10.0, 30.5)]),
                ink,
            );
            r.fill(polygon(&[(90.0, 90.0), (110.0, 90.0), (100.0, 108.0)]), ink);
            r.fill(polygon(&[(130.0, 90.0), (150.0, 90.0), (140.0, 100.0)]), ink);
        }));
    });
    wait!(engine.render(FrameTime::now()))?;
    // Frame 2 needs one strip cell 1098 texels wide — a band across the
    // 1100 px surface whose inflated coverage fits one strip. No live
    // shelf or virgin row takes it on the 1024 edge, and the cold shelves
    // eviction reclaims leave a dead band tall enough for its class.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                polygon(&[(1.0, 202.5), (1099.0, 202.5), (1099.0, 205.0), (1.0, 205.0)]),
                ink,
            );
        }));
    });
    let _ = sink.take();
    wait!(engine.render(FrameTime::now()))?;
    let grown = grows(&sink.take(), "glyph atlas");
    assert!(
        grown.iter().any(|new| *new >= 2048 * 2048),
        "a cell wider than the 1024 edge must grow the atlas edge: {grown:?}"
    );
    let pixels = wait!(surface.readback())?;
    let px = |x: u32, y: u32| pixels.pixels[(y * pixels.width + x) as usize];
    // The half-covered top row reads half ink across the cell's whole
    // width, past the old 1024 edge included.
    for x in [2, 512, 1050, 1097] {
        let [r, _, _, a] = px(x, 202);
        assert!((r - 0.4).abs() < 0.02 && a > 0.99, "row 202 at {x}: {r} {a}");
        let [r, _, _, _] = px(x, 203);
        assert!((r - 0.8).abs() < 0.02, "row 203 at {x}: {r}");
    }
    Ok(())
}
}

split_test! {
/// A frame's pending path cells hold no atlas origin yet: resolving
/// their still-`(0, 0)` UVs pins whatever shelf covers the atlas
/// origin, so the cold band at `y = 0` survives eviction and the
/// commit grows the atlas instead of reclaiming it (#2440).
fn a_pending_cell_does_not_pin_the_origin_shelf() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let surface =
        wait!(engine.surface(Offscreen::new((1030, 480), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(WorkingColor::new([0.0, 0.0, 0.0, 1.0]));
    let ink = WorkingColor::new([0.8, 0.3, 0.1, 1.0]);
    // Frame 1: a box with fractional top and bottom rows puts a class-8
    // strip shelf at the atlas origin. Rendered alone so it lands
    // before the page filler's allocations.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                polygon(&[(10.0, 10.5), (60.0, 10.5), (60.0, 30.5), (10.0, 30.5)]),
                ink,
            );
        }));
    });
    wait!(engine.render(FrameTime::now()))?;
    // Frame 2's fillers live on their own layer, so the root replace
    // below leaves every one of their shelves sampled: three clip
    // masks stack class-264/272/480 bands — exactly the rest of the
    // page — and their masked fills pin them every frame.
    let fillers = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&fillers);
        tx[&fillers].content(surface.record(|r| {
            for clip in [
                polygon(&[(420.0, 4.0), (550.0, 4.0), (485.0, 264.0)]),
                polygon(&[(556.0, 4.0), (686.0, 4.0), (621.0, 270.0)]),
                polygon(&[(692.0, 4.0), (822.0, 4.0), (757.0, 476.0)]),
            ] {
                r.clip(clip, |r| {
                    r.fill(Rect::new(0.0, 0.0, 1030.0, 480.0), ink);
                });
            }
        }));
    });
    wait!(engine.render(FrameTime::now()))?;
    // Frame 3: replace the content with one path whose single strip
    // cell — 1020 texels of class 8 — fits neither the origin shelf's
    // spent run nor the exhausted virgin rows. Reclaiming the cold
    // shelf at `y = 0` takes the cell; pinning that shelf through the
    // cell's unwritten UV would grow the atlas instead (#2440).
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                polygon(&[(1.0, 270.5), (1019.0, 270.5), (1019.0, 272.5), (1.0, 272.5)]),
                ink,
            );
        }));
    });
    let _ = sink.take();
    wait!(engine.render(FrameTime::now()))?;
    let events = sink.take();
    let grown = grows(&events, "glyph atlas");
    assert!(
        grown.is_empty(),
        "reclaiming the cold origin band must not grow the atlas: {grown:?}"
    );
    assert!(
        atlas_writes(&events).iter().any(|&(_, y, _, _)| y == 0),
        "the strip cell should land in the evicted band at y = 0: {:?}",
        atlas_writes(&events)
    );
    let pixels = wait!(surface.readback())?;
    let px = |x: u32, y: u32| pixels.pixels[(y * pixels.width + x) as usize];
    for x in [2, 512, 800, 1018] {
        let [r, _, _, a] = px(x, 270);
        assert!((r - 0.4).abs() < 0.02 && a > 0.99, "row 270 at {x}: {r} {a}");
        let [r, _, _, _] = px(x, 271);
        assert!((r - 0.8).abs() < 0.02, "row 271 at {x}: {r}");
    }
    Ok(())
}
}

split_test! {
/// A backdrop capture regrowing across frames drops the unsubmitted
/// group-1 bind groups that held the predecessor's view — promptly, at
/// the binding-generation bump, not at the next encode's stamp clear.
/// The capture itself is grow-only: never recreated smaller.
fn stale_bind_groups_retire_at_capture_regen() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))?;
    let group = surface.backdrop_group_unfiltered(cherenkov::CaptureScale::FULL);
    let glass = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                Rect::new(0.0, 0.0, 128.0, 128.0),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
        }));
        tx[surface.root()].push(&glass);
        tx[&glass]
            .clip(Rect::new(0.0, 0.0, 16.0, 16.0))
            .backdrop(group.sample());
    });
    let start = Instant::now();
    wait!(engine.render(FrameTime::unpresented_at(start)))?;
    surface.update(|tx| {
        tx[&glass].clip(Rect::new(0.0, 0.0, 64.0, 64.0));
    });
    wait!(engine.render(FrameTime::unpresented_at(start + Duration::from_millis(16))))?;
    let drops = bind_drops(&sink.take());
    assert!(
        drops
            .iter()
            .any(|(dropped, reason)| *dropped > 0 && *reason == "capture regen"),
        "no bind groups retired at capture regen: {drops:?}"
    );
    assert_eq!(
        wait!(engine.memory())?.backdrop_captures,
        Bytes(64 * 64 * 8),
        "the capture retained its largest frame size (grow-only)"
    );
    // Now shrink the clip: the capture must NOT follow the smaller
    // region — grow-only means no regen back down.
    surface.update(|tx| {
        tx[&glass].clip(Rect::new(0.0, 0.0, 16.0, 16.0));
    });
    wait!(engine.render(FrameTime::unpresented_at(start + Duration::from_millis(32))))?;
    assert_eq!(
        wait!(engine.memory())?.backdrop_captures,
        Bytes(64 * 64 * 8),
        "a smaller clip shrank the capture inside the frame path"
    );
    Ok(())
}
}

split_test! {
/// A small→big→small sequence renders correctly while earlier
/// submissions are still in flight, and an explicit `trim` afterwards
/// releases the big frame's scratch and capture textures.
fn small_big_small_with_work_in_flight() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let surface = wait!(engine.surface(Offscreen::new((256, 256), OffscreenFormat::LinearF16), || {}))?;
    let group = surface.backdrop_group_unfiltered(cherenkov::CaptureScale::FULL);
    let glass = surface.layer();
    let start = Instant::now();
    let mut was_big = false;
    let mut render = |big: bool, frame: u64| {
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|r| {
                r.fill(
                    Rect::new(0.0, 0.0, 256.0, 256.0),
                    WorkingColor::new([0.0, 0.0, 1.0, 1.0]),
                );
            }));
            if big && !was_big {
                tx[surface.root()].push(&glass);
                tx[&glass]
                    .clip(Rect::new(0.0, 0.0, 256.0, 256.0))
                    .backdrop(group.sample());
            } else if !big && was_big {
                tx[surface.root()].remove(&glass);
            }
        });
        was_big = big;
        engine.render(FrameTime::unpresented_at(start + Duration::from_millis(16 * frame)))
    };
    // No readback or poll between renders — submissions stay in flight.
    wait!(render(false, 0))?;
    wait!(render(true, 1))?;
    wait!(render(false, 2))?;
    wait!(render(true, 3))?;
    wait!(render(false, 4))?;
    let before_trim = wait!(engine.memory())?;
    engine.trim(Pressure::Moderate);
    let after_trim = wait!(engine.memory())?;
    assert!(
        after_trim.gpu < before_trim.gpu,
        "trim did not release the retired scratch/capture textures: \
         {before_trim:?} -> {after_trim:?}"
    );
    // The surface still renders after its scratch was trimmed.
    wait!(render(true, 5))?;
    assert_eq!(wait!(engine.memory())?.backdrop_captures, Bytes(256 * 256 * 8));
    Ok(())
}
}

split_test! {
fn isolation_storage_follows_content_changes_and_releases_old_bindings() -> Result<(), Box<dyn std::error::Error>> {
    let sink = Sink::default();
    let engine = wait!(diag_engine(&sink))?;
    // This supported high-precision output cannot use the f16 native epoch.
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF32), || {}))?;
    let reference_sink = Sink::default();
    let reference = wait!(Engine::<Gpu>::new(GpuConfig {
        scratch_format: cherenkov_gpu::ScratchFormat::LinearF16,
        alloc_diag: Some(reference_sink.clone()),
        ..GpuConfig::default()
    }))?;
    let reference_surface = wait!(reference.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF32), || {}))?;
    let layer = surface.layer();
    let reference_layer = reference_surface.layer();
    for (target, child) in [(&surface, &layer), (&reference_surface, &reference_layer)] {
        target.update(|tx| {
            tx[child].opacity(0.5f32);
            tx[target.root()].push(child);
        });
    }
    let mut float_bytes = None;
    for (step, (red, ratio)) in [(0.3, 2), (2.0, 1), (0.3, 2)].into_iter().enumerate() {
        for (target, child) in [(&surface, &layer), (&reference_surface, &reference_layer)] {
            target.update(|tx| {
                tx[child].content(target.record(|canvas| {
                    canvas.fill(Rect::new(8., 8., 40., 40.), WorkingColor::new([red, 0.1, 0.05, 1.0]));
                    canvas.fill(Rect::new(24., 24., 56., 56.), WorkingColor::new([0.05, 0.1, 0.3, 1.0]));
                }));
            });
        }
        let _ = sink.take();
        wait!(engine.render(FrameTime::now()))?;
        let events = sink.take();
        let allocated = grows(&events, "isolation scratch");
        assert_eq!(allocated.len(), 1);
        if step > 0 {
            assert!(bind_drops(&events).iter().any(|(count, reason)| *count > 0 && *reason == "scratch regen"));
        }
        wait!(reference.render(FrameTime::now()))?;
        let reference_growth = grows(&reference_sink.take(), "isolation scratch");
        if step == 0 {
            assert_eq!(reference_growth.len(), 1);
            float_bytes = Some(reference_growth[0]);
        } else {
            assert_eq!(reference_growth, [] as [u64; 0]);
        }
        assert_eq!(allocated[0] * ratio, float_bytes.expect("initial f16 allocation"));
        let actual = wait!(surface.readback())?;
        let expected = wait!(reference_surface.readback())?;
        assert_images_match(&F32Image::from(expected), &F32Image::from(actual));
    }
    Ok(())
}
}

/// Live bytes of the `label` resources the events created, grew and retired.
fn live_bytes(events: &[AllocEvent], label: &'static str) -> i128 {
    events
        .iter()
        .map(|event| match event.kind {
            EventKind::Create {
                label: l, bytes, ..
            } if l == label => i128::from(bytes),
            EventKind::Grow {
                label: l, old, new, ..
            } if l == label => i128::from(new) - i128::from(old),
            EventKind::Retire {
                label: l, bytes, ..
            } if l == label => -i128::from(bytes),
            _ => 0,
        })
        .sum()
}

split_test! {
/// The picture share bounds the picture images every surface keeps, not
/// each surface's own: three surfaces whose pictures each fit the share but
/// not together never hold more than it, whether they are lowered together
/// or one surface is lowered while the others keep composing theirs.
fn picture_images_share_one_engine_wide_budget() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::Picture;
    use cherenkov::kurbo::Affine;
    const SIDE: u32 = 1024;
    const RED: WorkingColor = WorkingColor::new([1.0, 0.0, 0.0, 1.0]);
    let sink = Sink::new();
    let gpu = Bytes::mib(36);
    let share = i128::from(gpu.0 / 2);
    let engine = wait!(Engine::<Gpu>::new(GpuConfig {
        alloc_diag: Some(sink.clone()),
        budget: cherenkov::Budget {
            gpu,
            ..cherenkov::Budget::default()
        },
        ..Default::default()
    }))?;
    let mut surfaces = Vec::new();
    for _ in 0..3 {
        let surface = wait!(engine.surface(Offscreen::new((SIDE, SIDE), OffscreenFormat::LinearF16), || {}))?;
        surface.clear_color(WorkingColor::new([0.0, 0.0, 0.0, 1.0]));
        surfaces.push(surface);
    }
    let side = f64::from(SIDE);
    let record = |inset: f64| {
        Picture::record(|c| {
            c.fill(
                polygon(&[(inset, 1.0), (side - 1.0, inset), (side - inset, side - 1.0), (1.0, side - inset)]),
                RED,
            );
        })
    };
    let mut live = 0;
    let mut pictures = 0;
    for (step, inset) in [2.0, 3.0, 4.0].into_iter().enumerate() {
        // The first frame lowers every surface in one batch; later frames
        // replace one surface's picture while the others keep theirs.
        let changed: &[usize] = if step == 0 { &[0, 1, 2] } else { &[step] };
        for (&index, offset) in changed.iter().zip([0.0, 1.0, 2.0]) {
            let surface = &surfaces[index];
            let picture = record(inset + offset);
            surface.update(|tx| {
                tx[surface.root()].content(surface.record(|c| c.picture(&picture, Affine::IDENTITY)));
            });
        }
        wait!(engine.render(FrameTime::now()))?;
        let events = sink.take();
        live += live_bytes(&events, "projective image");
        pictures = pictures.max(
            events
                .iter()
                .filter(|event| matches!(event.kind, EventKind::Create { label: "projective image", .. }))
                .count(),
        );
        assert!(
            live <= share,
            "frame {step}: picture images hold {live} bytes, more than the {share}-byte picture share"
        );
        for surface in &surfaces {
            let pixels = wait!(surface.readback())?;
            let centre = pixels.pixels[(SIDE / 2 * pixels.width + SIDE / 2) as usize];
            assert!(centre[0] > 0.99 && centre[1] < 0.01, "frame {step}: every picture draws, retained or not");
        }
    }
    assert!(pictures > 0, "the share retains pictures");
    Ok(())
}
}

split_test! {
/// A picture wider than a device texture stays cached through bounded visible
/// cells, including a distant scroll and a return to previously visible pixels.
fn oversized_picture_keeps_visible_tiles_within_budget() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::Picture;
    use cherenkov::kurbo::Affine;
    use nami::Binding;
    let sink = Sink::new();
    let budget = Bytes::mib(32);
    let engine = wait!(Engine::<Gpu>::new(GpuConfig {
        alloc_diag: Some(sink.clone()),
        budget: cherenkov::Budget { gpu: budget, ..Default::default() },
        ..Default::default()
    }))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 64), OffscreenFormat::LinearF16), || {}))?;
    // 65536 exceeds the native texture dimension on the supported mobile GPUs.
    let picture = Picture::record(|c| c.fill(Rect::new(0.0, 0.0, 65536.0, 64.0),
        WorkingColor::new([0.0, 1.0, 0.0, 1.0])));
    let placement = Binding::container(Affine::IDENTITY);
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| c.picture(&picture, placement.clone())));
    });
    let mut live = 0;
    for x in [0.0, 128.25, 65000.0, 0.0] {
        placement.set(Affine::translate((-x, 0.0)));
        wait!(engine.render(FrameTime::now()))?;
        live += live_bytes(&sink.take(), "projective image");
        assert!(live > 0, "the oversized picture must use retained images");
        assert!(live <= i128::from(budget.0 / 2), "visible tiles obey the picture share");
        let pixels = wait!(surface.readback())?;
        assert!(pixels.pixels[32 * 128 + 64][1] > 0.99);
    }
    Ok(())
}
}

split_test! {
/// Re-recording one small command preserves unrelated pixels in retained tiles.
fn picture_rerecord_keeps_damage_local() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::Picture;
    use cherenkov::kurbo::Affine;
    let engine = wait!(Engine::<Gpu>::new(GpuConfig::default()))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 64), OffscreenFormat::LinearF16), || {}))?;
    let edits = [
        Some((10_u32, [1.0, 0.0, 0.0, 1.0])),
        Some((10_u32, [0.0, 1.0, 0.0, 1.0])),
        Some((18_u32, [0.0, 1.0, 0.0, 1.0])),
        None,
    ];
    for (step, edit) in edits.into_iter().enumerate() {
        let picture = Picture::record(|c| {
            c.fill(Rect::new(0.0, 0.0, 128.0, 64.0), WorkingColor::new([0.0, 0.0, 0.5, 1.0]));
            if let Some((x, color)) = edit {
                c.fill(Rect::new(f64::from(x), 10.0, f64::from(x + 4), 14.0), WorkingColor::new(color));
            }
        });
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| c.picture(&picture, Affine::IDENTITY)));
        });
        wait!(engine.render(FrameTime::now()))?;
        let pixels = wait!(surface.readback())?;
        if let Some((x, _)) = edit {
            let column = usize::try_from(x + 2)?;
            let channel = usize::from(step != 0);
            assert!(pixels.pixels[12 * 128 + column][channel] > 0.99);
        }
        if step >= 2 {
            assert!(pixels.pixels[12 * 128 + 12][2] > 0.49, "movement clears the old position");
        }
        if edit.is_none() {
            assert!(pixels.pixels[12 * 128 + 20][2] > 0.49, "removal clears the last position");
        }
        assert!(pixels.pixels[32 * 128 + 64][2] > 0.49);
        if step != 0 {
            let stats = engine.stats();
            assert!(stats.damaged_surface_pixels * 20 < stats.surface_pixels,
                "small picture edit damages {} of {} surface pixels", stats.damaged_surface_pixels, stats.surface_pixels);
        }
    }
    Ok(())
}
}

split_test! {
/// Gradient stop edits keep their command identity distinct, and their dirty
/// texels map through rotation and nonuniform scale into the surface.
fn transformed_picture_gradient_edit_keeps_damage_local() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::{Picture, LinearGradient};
    use cherenkov::kurbo::{Affine, Point};
    let engine = wait!(Engine::<Gpu>::new(GpuConfig::default()))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 64), OffscreenFormat::LinearF16), || {}))?;
    let transform = Affine::translate((32.25, 12.5)) * Affine::rotate(0.2) * Affine::scale_non_uniform(1.2, 0.8);
    for step in 0..2 {
        let color = if step == 0 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0, 1.0] };
        let picture = Picture::record(|c| {
            c.fill(Rect::new(-100.0, -100.0, 256.0, 256.0), WorkingColor::new([0.0, 0.0, 0.5, 1.0]));
            c.fill(Rect::new(10.0, 10.0, 16.0, 16.0),
                LinearGradient::new((10.0, 10.0), (16.0, 16.0))
                    .stop(0.0, WorkingColor::new(color))
                    .stop(1.0, WorkingColor::new([color[0] * 0.8, color[1] * 0.8, 0.0, 1.0])));
        });
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| c.picture(&picture, transform)));
        });
        wait!(engine.render(FrameTime::now()))?;
        let pixels = wait!(surface.readback())?;
        let point = transform * Point::new(13.0, 13.0);
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "the test point lies inside the surface")]
        let index = point.y as usize * 128 + point.x as usize;
        assert!(pixels.pixels[index][step] > 0.7, "new gradient paint reaches the transformed tile");
        if step != 0 {
            let stats = engine.stats();
            assert!(stats.damaged_surface_pixels * 20 < stats.surface_pixels,
                "mapped edit damages {} of {} surface pixels", stats.damaged_surface_pixels, stats.surface_pixels);
        }
    }
    Ok(())
}
}

split_test! {
/// Diagnostic ink is rendered separately and never enters the observed cache.
fn damage_report_overlay_preserves_retained_pixels() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::{Picture, kurbo::Affine};
    let (sender, receiver) = std::sync::mpsc::channel();
    let engine = wait!(Engine::<Gpu>::new(GpuConfig {
        damage_diag: Some(sender),
        ..Default::default()
    }))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 64), OffscreenFormat::LinearF16), || {}))?;
    for step in 0..2 {
        let picture = Picture::record(|c| {
            c.fill(Rect::new(0.0, 0.0, 256.0, 64.0), WorkingColor::new([0.1, 0.1, 0.3, 1.0]));
            let color = if step == 0 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0, 1.0] };
            c.fill(Rect::new(10.0, 10.0, 14.0, 14.0), WorkingColor::new(color));
        });
        surface.update(|tx| { tx[surface.root()].content(surface.record(|c| c.picture(&picture, Affine::IDENTITY))); });
        wait!(engine.render(FrameTime::now()))?;
        let report = receiver.try_recv()?;
        assert_eq!(report.size, (128, 64));
        assert_eq!(Some(report.frame), engine.stats().frame);
        assert_eq!(report.damage.pixel_area(), engine.stats().damaged_surface_pixels);
        assert!(!report.tiles.is_empty());
        assert!(report.tiles.iter().any(|tile| tile.repainted));
        if step == 0 {
            assert!(report.damage.is_full());
            continue;
        }
        assert!(report.damage.pixel_area() * 20 < 128 * 64);
        let before = wait!(surface.readback())?;
        let debug_engine = wait!(Engine::<Gpu>::new(GpuConfig::default()))?;
        let debug_surface = wait!(debug_engine.surface(Offscreen::new(report.size, OffscreenFormat::LinearF16), || {}))?;
        let overlay = report.overlay();
        debug_surface.update(|tx| { tx[debug_surface.root()].content(debug_surface.record(|c| {
            c.picture(&picture, Affine::IDENTITY);
            c.picture(&overlay, Affine::IDENTITY);
        })); });
        wait!(debug_engine.render(FrameTime::now()))?;
        let output = wait!(debug_surface.readback())?;
        #[cfg(not(target_arch = "wasm32"))]
        F32Image::from(output).write_png(&std::env::temp_dir().join("cherenkov-2558-damage-overlay.png"))?;
        let after = wait!(surface.readback())?;
        assert_images_match(&F32Image::from(before), &F32Image::from(after));
    }
    Ok(())
}
}

split_test! {
/// A multi-cell `Picture` realization overwrites `emissions[i]` as later cells
/// cull leaves emitted by earlier cells, leaving earlier cells' placed
/// `KIND_GLYPH` / `KIND_REGION` atlas hits only in `surf.frame.instances`.
/// `replay_pins` must pin those placed frame cells so an atlas repack in the
/// same commit relocates them instead of dropping them and panicking in
/// `remap_surface`.
fn picture_realization_pins_cached_atlas_cells_across_repack()
-> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::{FontSource, Glyph, GlyphRun, GlyphStyle, Picture, kurbo::Affine};
    const SLIVER: u32 = 256;
    const FONT_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../scenes/fonts/NotoSans.ttf");
    let sink = Sink::new();
    let engine = wait!(diag_engine(&sink))?;
    let font = engine.font(FontSource::bytes(std::fs::read(FONT_PATH)?))?;
    let surface =
        wait!(engine.surface(Offscreen::new((1024, 512), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(WorkingColor::new([0.0, 0.0, 0.0, 1.0]));
    let ink = WorkingColor::new([0.9, 0.2, 0.1, 1.0]);
    let glyph_run = GlyphRun {
        font: font.id(),
        size: 32.0,
        coords: Vec::new().into(),
        glyphs: vec![Glyph {
            id: 36,
            x: 16.0,
            y: 34.0,
            transform: None,
        }]
        .into(),
        style: GlyphStyle::Fill,
    };

    // Frame 1: rasterize the glyph in cell 0 of a 2-cell retained Picture.
    let pic_a = Picture::record(|r| {
        r.glyphs(glyph_run.clone(), ink);
        r.fill(Rect::new(0.0, 0.0, 4.0, 4.0), WorkingColor::new([0.0, 0.0, 0.8, 1.0]));
        r.fill(Rect::new(900.0, 0.0, 904.0, 4.0), WorkingColor::new([0.0, 0.0, 0.8, 1.0]));
    });
    let pic_layer = surface.layer();
    let overflow_layer = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&pic_layer);
        tx[surface.root()].push(&overflow_layer);
        tx[&pic_layer].content(surface.record(|r| r.picture(&pic_a, Affine::IDENTITY)));
    });
    wait!(engine.render(FrameTime::now()))?;
    let start = atlas_creates(&sink.take())
        .into_iter()
        .next()
        .expect("the first frame creates the glyph atlas");
    let baseline = wait!(surface.readback())?;

    // Frame 2: realize a new 2-cell Picture reusing the cached glyph in cell 0
    // (placed in `surf.frame.instances`, then cleared from `emissions` when
    // cell 1 culls the off-cell `Op::Glyphs`) while `overflow_layer` forces an
    // atlas repack in the same commit.
    let pic_b = Picture::record(|r| {
        r.glyphs(glyph_run.clone(), ink);
        r.fill(Rect::new(0.0, 0.0, 4.0, 4.0), WorkingColor::new([0.0, 0.8, 0.0, 1.0]));
        r.fill(Rect::new(900.0, 0.0, 904.0, 4.0), WorkingColor::new([0.0, 0.8, 0.0, 1.0]));
    });
    let count = u32::try_from(start.div_ceil(2 * u64::from(SLIVER)))? + 1;
    surface.update(|tx| {
        tx[&pic_layer].content(surface.record(|r| r.picture(&pic_b, Affine::IDENTITY)));
        tx[&overflow_layer].content(surface.record(|r| {
            for i in 0..count {
                let x = f64::from(80 + i / 120);
                let y = f64::from(4 * (i % 120) + 8);
                let right = x + f64::from(SLIVER);
                r.fill(
                    polygon(&[(x, y + 0.5), (right, y + 0.5), (right, y + 2.5), (x, y + 2.5)]),
                    WorkingColor::new([0.1, 0.3, 0.8, 1.0]),
                );
            }
        }));
    });
    let _ = sink.take();
    wait!(engine.render(FrameTime::now()))?;
    let events = sink.take();
    assert!(
        grows(&events, "glyph atlas").iter().any(|new| *new > start),
        "test must trigger an atlas repack"
    );
    let after = wait!(surface.readback())?;
    assert_images_match(
        &F32Image::from(baseline.crop(8..48, 4..44)),
        &F32Image::from(after.crop(8..48, 4..44)),
    );
    Ok(())
}
}
