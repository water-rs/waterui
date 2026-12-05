//! Analytic convex polygon (`KIND_CONVEX`) and stroked polyline (`Op::Polyline`)
//! rendering verified against the general path route across winding orders,
//! reflections, clips, cap/join combinations, hairpins, foldbacks, thin
//! sub-pixel strokes, translucency, non-isotropic transforms, and retained
//! replay.

use cherenkov::kurbo::{Affine, BezPath, Cap, Join, PathEl, Point, Rect, Stroke};
use cherenkov::{__engine_fn as split_fn, __engine_test as split_test, __engine_wait as wait};
use cherenkov::{Draw, Fixed, WorkingColor};
use cherenkov::{Engine, EngineError, Offscreen, OffscreenFormat};
use cherenkov_gpu::{Gpu, GpuConfig};
use cherenkov_oracle::F32Image;
use cherenkov_oracle::metrics::assert_images_match;

const CLEAR: WorkingColor = WorkingColor::new([0.05, 0.08, 0.12, 1.0]);
const OPAQUE_CORAL: WorkingColor = WorkingColor::new([0.92, 0.34, 0.22, 1.0]);
const OPAQUE_TEAL: WorkingColor = WorkingColor::new([0.14, 0.68, 0.62, 1.0]);
const TRANSLUCENT_GOLD: WorkingColor = WorkingColor::new([0.95, 0.75, 0.15, 0.45]);

fn image(readback: &cherenkov::Readback) -> F32Image {
    F32Image::from(readback)
}

split_fn! {
fn engine() -> Result<Option<Engine<Gpu>>, Box<dyn std::error::Error>> {
    match wait!(Engine::<Gpu>::new(GpuConfig::default())) {
        Ok(engine) => Ok(Some(engine)),
        Err(EngineError::Backend(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
}

split_fn! {
fn render(
    engine: &Engine<Gpu>,
    size: (u32, u32),
    draw: impl FnOnce(&mut cherenkov::Recorder),
) -> Result<cherenkov::Readback, Box<dyn std::error::Error>> {
    let surface = wait!(engine.surface(Offscreen::new(size, OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(CLEAR);
    let layer = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&layer);
    });
    surface.update(|tx| {
        tx[&layer].content(surface.record(draw));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    Ok(wait!(surface.readback())?)
}
}

/// Replaces the first `LineTo` with an identical straight `QuadTo` so the
/// geometry stays exact while bypassing the straight-segment analytic fast
/// paths (`Op::Convex` / `Op::Polyline`) and exercising the general path route.
fn as_general_path(path: &BezPath) -> BezPath {
    let mut out = BezPath::new();
    let mut prev = Point::ZERO;
    let mut replaced = false;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                prev = p;
                out.move_to(p);
            }
            PathEl::LineTo(p) if !replaced => {
                out.quad_to(prev.midpoint(p), p);
                prev = p;
                replaced = true;
            }
            PathEl::LineTo(p) => {
                prev = p;
                out.line_to(p);
            }
            other => out.push(other),
        }
    }
    out
}

fn regular_ngon(center: Point, radius: f64, sides: u32, phase: f64, ccw: bool) -> BezPath {
    let mut path = BezPath::new();
    for i in 0..sides {
        let idx = if ccw { i } else { sides - 1 - i };
        let a = phase + std::f64::consts::TAU * f64::from(idx) / f64::from(sides);
        let p = Point::new(
            radius.mul_add(a.cos(), center.x),
            radius.mul_add(a.sin(), center.y),
        );
        if i == 0 {
            path.move_to(p);
        } else {
            path.line_to(p);
        }
    }
    path.close_path();
    path
}

fn polyline_path(pts: &[(f64, f64)], closed: bool) -> BezPath {
    let mut path = BezPath::new();
    for (i, &(x, y)) in pts.iter().enumerate() {
        if i == 0 {
            path.move_to((x, y));
        } else {
            path.line_to((x, y));
        }
    }
    if closed {
        path.close_path();
    }
    path
}

split_test! {
fn analytic_convex_polygons_match_general_path_route() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine())? else {
        return Ok(());
    };
    let draw = |general: bool| {
        move |c: &mut cherenkov::Recorder| {
            let wrap = |p: BezPath| if general { as_general_path(&p) } else { p };
            for (idx, sides) in (3_u32..=8).enumerate() {
                let i = u32::try_from(idx).expect("small index");
                let cx = f64::from(i % 3).mul_add(40.0, 24.0);
                let cy = f64::from(i / 3).mul_add(44.0, 24.0);
                let poly = regular_ngon(
                    Point::new(cx, cy),
                    17.5,
                    sides,
                    0.27 * f64::from(i),
                    i % 2 == 0,
                );
                c.fill(wrap(poly), OPAQUE_CORAL);
            }
            // Reflected convex pentagon.
            c.transform(
                Fixed(Affine::translate((96.0, 96.0)) * Affine::scale_non_uniform(-1.0, 1.0)),
                |c| {
                    c.fill(
                        wrap(regular_ngon(Point::ZERO, 16.0, 5, 0.4, true)),
                        OPAQUE_TEAL,
                    );
                },
            );
            // Concave 5-point star (must reject analytic convex fast path).
            let mut star = BezPath::new();
            for i in 0..10 {
                let r = if i % 2 == 0 { 18.0 } else { 7.0 };
                let a = -std::f64::consts::FRAC_PI_2 + std::f64::consts::TAU * f64::from(i) / 10.0;
                let p = Point::new(f64::mul_add(r, a.cos(), 32.0), f64::mul_add(r, a.sin(), 100.0));
                if i == 0 {
                    star.move_to(p);
                } else {
                    star.line_to(p);
                }
            }
            star.close_path();
            c.fill(wrap(star), TRANSLUCENT_GOLD);
            // Clipped convex hexagon.
            c.clip(Rect::new(52.0, 82.0, 80.0, 118.0), |c| {
                c.fill(
                    wrap(regular_ngon(Point::new(66.0, 100.0), 18.0, 6, 0.15, true)),
                    OPAQUE_CORAL,
                );
            });
        }
    };
    let actual = wait!(render(&engine, (128, 128), draw(false)))?;
    let expected = wait!(render(&engine, (128, 128), draw(true)))?;
    assert_images_match(&image(&actual), &image(&expected));
    Ok(())
}
}

split_test! {
fn analytic_polylines_match_general_path_route_across_caps_joins_and_edge_cases()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine())? else {
        return Ok(());
    };
    let draw = |general: bool| {
        move |c: &mut cherenkov::Recorder| {
            let wrap = |p: BezPath| if general { as_general_path(&p) } else { p };
            let caps = [Cap::Butt, Cap::Square, Cap::Round];
            let joins = [Join::Miter, Join::Bevel, Join::Round];
            for (row, &cap) in caps.iter().enumerate() {
                for (col, &join) in joins.iter().enumerate() {
                    let ox = f64::from(u32::try_from(col).expect("3 joins")).mul_add(46.0, 10.0);
                    let oy = f64::from(u32::try_from(row).expect("3 caps")).mul_add(42.0, 12.0);
                    let path = polyline_path(
                        &[
                            (ox, oy + 24.0),
                            (ox + 16.0, oy + 4.0),
                            (ox + 34.0, oy + 22.0),
                        ],
                        false,
                    );
                    let style = Stroke::new(5.5)
                        .with_caps(cap)
                        .with_join(join)
                        .with_miter_limit(3.0);
                    c.stroke(wrap(path), style, OPAQUE_CORAL);
                }
            }
            // Closed polygon with miter limit bevel fallback and acute hairpin.
            let closed = polyline_path(&[(18.0, 152.0), (58.0, 146.0), (22.0, 166.0)], true);
            c.stroke(
                wrap(closed),
                Stroke::new(4.5).with_join(Join::Miter).with_miter_limit(2.0),
                OPAQUE_TEAL,
            );
            // Near-180° foldbacks (both turn signs) with round and bevel joins.
            let fold = polyline_path(&[(72.0, 148.0), (118.0, 152.0), (72.0, 152.05)], false);
            c.stroke(
                wrap(fold),
                Stroke::new(5.0).with_caps(Cap::Round).with_join(Join::Round),
                OPAQUE_CORAL,
            );
            let fold_rev = polyline_path(&[(186.0, 166.05), (140.0, 166.0), (186.0, 162.0)], false);
            c.stroke(
                wrap(fold_rev),
                Stroke::new(5.0).with_caps(Cap::Butt).with_join(Join::Bevel),
                OPAQUE_TEAL,
            );
            // Multi-segment zigzag combining a retracted acute join with an
            // adjacent bisector-split hairpin join on the same shared segment.
            let zigzag = polyline_path(
                &[
                    (190.0, 178.0),
                    (156.0, 184.0),
                    (174.0, 194.0),
                    (160.0, 182.0),
                    (132.0, 188.0),
                ],
                false,
            );
            c.stroke(
                wrap(zigzag),
                Stroke::new(4.8).with_caps(Cap::Round).with_join(Join::Miter),
                OPAQUE_CORAL,
            );
            // Sub-pixel 0.6 px stroke.
            let thin = polyline_path(&[(14.0, 184.0), (64.0, 176.0), (116.0, 188.0)], false);
            c.stroke(
                wrap(thin),
                Stroke::new(0.6).with_caps(Cap::Round).with_join(Join::Miter),
                OPAQUE_TEAL,
            );
            // Translucent self-intersecting polyline (single-pass union coverage).
            let x_path = polyline_path(
                &[(144.0, 20.0), (184.0, 62.0), (184.0, 20.0), (144.0, 62.0)],
                false,
            );
            c.stroke(
                wrap(x_path),
                Stroke::new(6.0).with_caps(Cap::Round).with_join(Join::Miter),
                TRANSLUCENT_GOLD,
            );
            // Non-isotropic sheared polyline (falls back to general stroke).
            c.transform(
                Fixed(Affine::new([1.5, 0.25, 0.0, 0.7, 136.0, 100.0])),
                |c| {
                    let p = polyline_path(&[(0.0, 0.0), (24.0, 14.0), (8.0, 32.0)], false);
                    c.stroke(wrap(p), Stroke::new(4.0).with_caps(Cap::Square), OPAQUE_CORAL);
                },
            );
        }
    };
    let actual = wait!(render(&engine, (200, 200), draw(false)))?;
    let expected = wait!(render(&engine, (200, 200), draw(true)))?;
    assert_images_match(&image(&actual), &image(&expected));
    Ok(())
}
}

split_test! {
fn retained_polyline_replay_under_clip_matches_fresh_render()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine())? else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(CLEAR);
    let layer = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&layer);
        tx[&layer].content(surface.record(|c| {
            let road = polyline_path(
                &[(12.0, 20.0), (54.0, 34.0), (40.0, 82.0), (96.0, 96.0)],
                false,
            );
            c.stroke(
                road,
                Stroke::new(6.0).with_caps(Cap::Round).with_join(Join::Miter),
                OPAQUE_CORAL,
            );
        }));
    });
    // Frame 1: realizes and retains multi-piece `full_instances`.
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    // Frame 2: replays retained emission unchanged under clip without re-realizing.
    surface.update(|tx| {
        tx[&layer].clip(Rect::new(20.0, 20.0, 90.0, 90.0));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let replayed = wait!(surface.readback())?;
    let fresh = wait!(render(&engine, (128, 128), |c| {
        c.clip(Rect::new(20.0, 20.0, 90.0, 90.0), |c| {
            let road = polyline_path(
                &[(12.0, 20.0), (54.0, 34.0), (40.0, 82.0), (96.0, 96.0)],
                false,
            );
            c.stroke(
                road,
                Stroke::new(6.0).with_caps(Cap::Round).with_join(Join::Miter),
                OPAQUE_CORAL,
            );
        });
    }))?;
    assert_images_match(&image(&replayed), &image(&fresh));
    Ok(())
}
}

fn waveform_polyline(count: usize, x0: f64, width: f64, cy: f64, amp: f64) -> BezPath {
    let mut path = BezPath::with_capacity(count);
    let step = width / f64::from(u32::try_from(count - 1).expect("count fits u32"));
    for i in 0..count {
        let fi = f64::from(u32::try_from(i).expect("index fits u32"));
        let x = fi.mul_add(step, x0);
        let t = fi * 0.01;
        let wave = 0.2_f64.mul_add(
            (17.3 * t).sin(),
            0.3_f64.mul_add((3.1 * t).cos(), 0.5 * t.sin()),
        );
        let y = amp.mul_add(-wave, cy);
        if i == 0 {
            path.move_to((x, y));
        } else {
            path.line_to((x, y));
        }
    }
    path
}

split_test! {
fn streaming_long_polylines_match_general_path_route()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine())? else {
        return Ok(());
    };
    let draw = |general: bool| {
        move |c: &mut cherenkov::Recorder| {
            let wrap = |p: BezPath| if general { as_general_path(&p) } else { p };
            // 512-vertex chart-density open polyline with gentle fused miters,
            // sharp retracted miters, and bisector-split acute turns.
            c.stroke(
                wrap(waveform_polyline(512, 10.0, 236.0, 48.0, 32.0)),
                Stroke::new(2.5)
                    .with_caps(Cap::Butt)
                    .with_join(Join::Miter)
                    .with_miter_limit(4.0),
                OPAQUE_CORAL,
            );
            // 36-vertex open polyline with round caps and round joins.
            c.stroke(
                wrap(waveform_polyline(36, 14.0, 228.0, 114.0, 22.0)),
                Stroke::new(5.0).with_caps(Cap::Round).with_join(Join::Round),
                OPAQUE_TEAL,
            );
            // 32-vertex closed scalloped loop with bevel joins (including
            // duplicate consecutive vertex to exercise degenerate skipping).
            let mut closed = BezPath::new();
            for i in 0u32..32 {
                let a = std::f64::consts::TAU * f64::from(i) / 32.0;
                let r: f64 = if i % 2 == 0 { 32.0 } else { 20.0 };
                let p = Point::new(r.mul_add(a.cos(), 56.0), r.mul_add(a.sin(), 188.0));
                if i == 0 {
                    closed.move_to(p);
                } else {
                    closed.line_to(p);
                    if i == 7 {
                        closed.line_to(p);
                    }
                }
            }
            closed.close_path();
            c.stroke(
                wrap(closed),
                Stroke::new(3.5).with_join(Join::Bevel),
                OPAQUE_CORAL,
            );
            // Translucent 24-vertex long polyline (must fall back to general
            // coverage route for single-pass union coverage).
            c.stroke(
                wrap(waveform_polyline(24, 116.0, 120.0, 174.0, 20.0)),
                Stroke::new(5.0).with_caps(Cap::Square).with_join(Join::Miter),
                TRANSLUCENT_GOLD,
            );
            // Non-isotropic sheared 20-vertex long polyline (must fall back).
            c.transform(
                Fixed(Affine::new([1.3, 0.25, 0.0, 0.65, 118.0, 212.0])),
                |c| {
                    c.stroke(
                        wrap(waveform_polyline(20, 0.0, 88.0, 0.0, 14.0)),
                        Stroke::new(3.5).with_caps(Cap::Butt).with_join(Join::Miter),
                        OPAQUE_TEAL,
                    );
                },
            );
        }
    };
    let actual = wait!(render(&engine, (256, 256), draw(false)))?;
    let expected = wait!(render(&engine, (256, 256), draw(true)))?;
    assert_images_match(&image(&actual), &image(&expected));
    // Also verify a 2,000-vertex waveform at chart resolution matches the
    // general path route cleanly.
    let chart_wave = |general: bool| {
        move |c: &mut cherenkov::Recorder| {
            let p = waveform_polyline(2000, 20.0, 920.0, 64.0, 48.0);
            c.stroke(
                if general { as_general_path(&p) } else { p },
                Stroke::new(2.5)
                    .with_caps(Cap::Butt)
                    .with_join(Join::Miter)
                    .with_miter_limit(4.0),
                OPAQUE_CORAL,
            );
        }
    };
    let actual_2k = wait!(render(&engine, (960, 128), chart_wave(false)))?;
    let expected_2k = wait!(render(&engine, (960, 128), chart_wave(true)))?;
    assert_images_match(&image(&actual_2k), &image(&expected_2k));
    Ok(())
}
}

split_test! {
fn retained_long_polyline_replay_under_clip_matches_fresh_render()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine())? else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((160, 160), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(CLEAR);
    let layer = surface.layer();
    let wave = waveform_polyline(256, 12.0, 136.0, 80.0, 48.0);
    surface.update(|tx| {
        tx[surface.root()].push(&layer);
        tx[&layer].content(surface.record(|c| {
            c.stroke(
                wave.clone(),
                Stroke::new(3.0).with_caps(Cap::Butt).with_join(Join::Miter),
                OPAQUE_CORAL,
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    surface.update(|tx| {
        tx[&layer].clip(Rect::new(28.0, 32.0, 132.0, 128.0));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let replayed = wait!(surface.readback())?;
    let fresh = wait!(render(&engine, (160, 160), |c| {
        c.clip(Rect::new(28.0, 32.0, 132.0, 128.0), |c| {
            c.stroke(
                wave,
                Stroke::new(3.0).with_caps(Cap::Butt).with_join(Join::Miter),
                OPAQUE_CORAL,
            );
        });
    }))?;
    assert_images_match(&image(&replayed), &image(&fresh));
    Ok(())
}
}
