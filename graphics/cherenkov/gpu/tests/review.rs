//! Tests for the slice-1 review fixes: atlas growth as a result, the
//! clear-only dirty flag, dropped-surface cleanup, the oracle-exact radial
//! gradient parameter and the zero-size surface error.

use cherenkov::kurbo::{Point, Rect};
use cherenkov::{__engine_fn as split_fn, __engine_test as split_test, __engine_wait as wait};
use cherenkov::{
    Budget, Bytes, Engine, EngineError, Offscreen, OffscreenFormat, RenderError, SurfaceError,
};
use cherenkov::{Draw, GlyphRun, WorkingColor};
use cherenkov_gpu::{Gpu, GpuConfig, TimestampSupport};
use cherenkov_oracle::metrics::assert_images_match;
use cherenkov_oracle::paint::radial_t;

split_fn! {
/// An engine under `config`, or `None` when no adapter exists.
fn engine(config: GpuConfig) -> Option<Engine<Gpu>> {
    match wait!(Engine::<Gpu>::new(config)) {
        Ok(engine) => Some(engine),
        Err(EngineError::Backend(_)) => None,
        Err(e) => panic!("engine init failed: {e}"),
    }
}
}

/// The committed corpus subset of Noto Sans (never a host system font).
const FONT_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../scenes/fonts/NotoSans.ttf");

/// Glyph ids the subset has outlines for.
const FONT_GLYPHS: u32 = 200;

split_fn! {
fn make(
    engine: &Engine<Gpu>,
    font: cherenkov::FontId,
    color: WorkingColor,
) -> Result<cherenkov::Surface<Gpu>, Box<dyn std::error::Error>> {
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(Rect::new(8.0, 8.0, 56.0, 56.0), color);
            // Shared atlas contention: both surfaces raster the same
            // glyphs on their own thread.
            for run in text_runs(font, 96, 10.0) {
                c.glyphs(run, WorkingColor::WHITE);
            }
        }));
    });
    Ok(surface)
}
}

fn font() -> cherenkov::FontSource {
    cherenkov::FontSource::bytes(std::fs::read(FONT_PATH).expect("scenes/fonts/NotoSans.ttf"))
}

/// `count` distinct glyph-cache entries at `size` px, tiled on a grid: the
/// glyph ids cycle through the subset, and each cycle steps the size so no
/// two entries share an atlas cell. Rows wrap after six so every run stays
/// inside a 512 px target: the lowering culls runs outside it before they
/// reach the atlas.
#[expect(clippy::cast_precision_loss)]
fn text_runs(font: cherenkov::FontId, count: u32, size: f32) -> Vec<GlyphRun> {
    (0..count.div_ceil(FONT_GLYPHS))
        .map(|cycle| {
            let size = (cycle as f32).mul_add(2.0, size);
            let glyphs: Vec<_> = (cycle * FONT_GLYPHS
                ..(cycle * FONT_GLYPHS + FONT_GLYPHS).min(count))
                .map(|i| cherenkov::Glyph {
                    id: 1 + i % FONT_GLYPHS,
                    x: (i % 32) as f32 * (size * 0.8),
                    y: (1 + (i / 32) % 6) as f32 * size,
                    transform: None,
                })
                .collect();
            GlyphRun {
                font,
                size,
                coords: Vec::new().into(),
                glyphs: glyphs.into(),
                style: cherenkov::GlyphStyle::Fill,
            }
        })
        .collect()
}

split_fn! {
fn render_text(
    config: GpuConfig,
    count: u32,
    size: f32,
) -> Option<Result<Vec<[f32; 4]>, RenderError>> {
    let engine = wait!(engine(config))?;
    let font = engine.font(font()).expect("font");
    let surface = wait!(engine
        .surface(Offscreen::new((512, 512), OffscreenFormat::LinearF16), || {}))
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            for run in text_runs(font.id(), count, size) {
                c.glyphs(run, WorkingColor::WHITE);
            }
        }));
    });
    Some(match wait!(engine.render(cherenkov::FrameTime::now())) {
        Ok(_) => wait!(surface.readback()).map(|r| r.pixels),
        Err(e) => Err(e),
    })
}
}

split_test! {
/// A 128-glyph run renders identically whether the atlas can grow or is
/// capped at its start size; a 2000-glyph live set overflows the cap.
fn a_full_atlas_grows_then_reports_exhaustion() -> Result<(), Box<dyn std::error::Error>> {
    let tiny = GpuConfig {
        budget: Budget {
            gpu: Bytes::mib(1),
            ..Budget::default()
        },
        ..GpuConfig::default()
    };
    let (Some(big), Some(small)) = (
        wait!(render_text(GpuConfig::default(), 128, 48.0)),
        wait!(render_text(tiny.clone(), 128, 48.0)),
    ) else {
        return Ok(());
    };
    let big = big?;
    let small = small?;
    assert!(big.iter().any(|p| p[3] > 0.0), "default render is empty");
    assert!(small.iter().any(|p| p[3] > 0.0), "capped render is empty");
    let image = |pixels: Vec<[f32; 4]>| cherenkov_oracle::F32Image {
        width: 512,
        height: 512,
        pixels,
    };
    assert_images_match(&image(big), &image(small));
    // A live set that does not fit the capped atlas exhausts it.
    let Some(exhausted) = wait!(render_text(tiny, 2000, 48.0)) else {
        return Ok(());
    };
    assert!(
        matches!(&exhausted, Err(RenderError::AtlasExhausted)),
        "expected AtlasExhausted, got {exhausted:?}"
    );
    Ok(())
}
}

split_test! {
/// A clear-colour-only commit marks the surface dirty and re-renders.
fn a_clear_only_commit_renders() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((16, 16), OffscreenFormat::LinearF16), || {}))?;
    surface.clear_color(WorkingColor::new([1.0, 0.0, 0.0, 1.0]));
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert!(wait!(surface.readback())?.pixels[0][0] > 0.9, "red clear");
    surface.clear_color(WorkingColor::new([0.0, 0.0, 1.0, 1.0]));
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let [r, g, b, a] = wait!(surface.readback())?.pixels[0];
    assert!(
        b > 0.9 && r < 0.1 && g < 0.1 && a > 0.9,
        "blue clear: {r} {g} {b} {a}"
    );
    Ok(())
}
}

split_test! {
/// Dropping a surface releases its engine entry and GPU textures.
fn dropped_surfaces_do_not_leak() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let before = wait!(engine.memory())?.gpu;
    for _ in 0..200 {
        drop(wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?);
    }
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(engine.live_surfaces(), 0, "surfaces still live");
    assert_eq!(wait!(engine.memory())?.gpu, before, "gpu memory grew");
    Ok(())
}
}

/// The oracle's form of a [`radial_fill`] gradient, for its `radial_t`.
const fn oracle_radial(
    center0: (f64, f64),
    r0: f64,
    center1: (f64, f64),
    r1: f64,
) -> cherenkov_scene::RadialGradient {
    cherenkov_scene::RadialGradient {
        center0: Point::new(center0.0, center0.1),
        r0,
        center1: Point::new(center1.0, center1.1),
        r1,
        stops: Vec::new(),
        extend: cherenkov_scene::Extend::Pad,
        interpolation: cherenkov_scene::ColorSpace::Srgb,
    }
}

fn radial_fill(
    center0: (f64, f64),
    r0: f64,
    center1: (f64, f64),
    r1: f64,
) -> cherenkov::RadialGradient {
    cherenkov::RadialGradient {
        start_center: Point::new(center0.0, center0.1),
        start_radius: r0,
        end_center: Point::new(center1.0, center1.1),
        end_radius: r1,
        stops: vec![
            cherenkov::ColorStop {
                offset: 0.0,
                color: WorkingColor::new([0.0, 0.0, 0.0, 1.0]),
            },
            cherenkov::ColorStop {
                offset: 1.0,
                color: WorkingColor::new([1.0, 1.0, 1.0, 1.0]),
            },
        ],
        extend: cherenkov::Extend::Pad,
        interpolation: cherenkov::Interpolation::Working,
    }
}

split_fn! {
fn render_radial(gradient: cherenkov::RadialGradient) -> Option<Vec<[f32; 4]>> {
    let engine = wait!(engine(GpuConfig::default()))?;
    let surface = wait!(engine
        .surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(0.0, 0.0, 128.0, 128.0),
                cherenkov::Paint::Radial(gradient),
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now())).expect("render");
    Some(wait!(surface.readback()).expect("readback").pixels)
}
}

split_test! {
/// Identical circles (c0 == c1, r0 == r1) are a hard edge at r0 under pad:
/// the oracle's t = -∞ inside takes the first stop, t = +∞ outside the last.
#[expect(clippy::cast_possible_truncation)]
fn identical_circles_draw_a_hard_edge() {
    let (c, r) = ((64., 64.), 20.);
    let Some(pixels) = wait!(render_radial(radial_fill(c, r, c, r))) else {
        return;
    };
    let oracle = oracle_radial(c, r, c, r);
    // Pixel centres land at half-integer coordinates: (83, 64) is 19.5 from
    // the centre, (84, 64) is 20.5.
    for (x, inside) in [(74u8, true), (83, true), (84, false), (94, false)] {
        let t = radial_t(Point::new(f64::from(x) + 0.5, 64.5), &oracle);
        assert!(
            t.is_infinite() && t.is_sign_negative() == inside,
            "oracle t at ({x}, 64): {t}"
        );
        let want = t.clamp(0.0, 1.0) as f32;
        let got = pixels[64 * 128 + usize::from(x)];
        assert!((got[0] - want).abs() < 1e-3, "pixel ({x}, 64): {got:?}, want {want}");
    }
}
}

split_fn! {
fn render_radial_result(
    gradient: cherenkov::RadialGradient,
) -> Option<Result<(), cherenkov::RenderError>> {
    let engine = wait!(engine(GpuConfig::default()))?;
    let surface = wait!(engine
        .surface(Offscreen::new((16, 16), OffscreenFormat::LinearF16), || {}))
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(0.0, 0.0, 16.0, 16.0),
                cherenkov::Paint::Radial(gradient),
            );
        }));
    });
    Some(wait!(engine.render(cherenkov::FrameTime::now())).map(|_| ()))
}
}

split_test! {
/// Identical circles have no repeat or reflect form: lowering rejects them.
fn identical_circles_reject_repeat_and_reflect() {
    for extend in [cherenkov::Extend::Repeat, cherenkov::Extend::Reflect] {
        let gradient = cherenkov::RadialGradient {
            extend,
            ..radial_fill((8., 8.), 4., (8., 8.), 4.)
        };
        let Some(result) = wait!(render_radial_result(gradient)) else {
            return;
        };
        let Err(err) = result else {
            panic!("identical circles rendered under {extend:?}");
        };
        assert!(
            matches!(err, cherenkov::RenderError::IdenticalRadialCircles(e) if e == extend),
            "{extend:?}: {err}"
        );
    }
}
}

split_test! {
/// A cone where the quadratic's negative-radius branch matters: the shader
/// follows the oracle, including NaN outside the cone.
#[expect(clippy::cast_precision_loss)]
#[expect(clippy::cast_possible_truncation)]
fn a_cone_gradient_matches_the_oracle() {
    let c0 = (32., 64.);
    let c1 = (72., 64.);
    let oracle = oracle_radial(c0, 0., c1, 30.);
    let Some(pixels) = wait!(render_radial(radial_fill(c0, 0., c1, 30.))) else {
        return;
    };
    let at = |x: usize, y: usize| pixels[y * 128 + x];
    // Pixels where the oracle's discriminant is negative get NaN →
    // transparent.
    for (x, y) in [(32, 20), (10, 20), (32, 44)] {
        let t = radial_t(Point::new(x as f64 + 0.5, y as f64 + 0.5), &oracle);
        assert!(t.is_nan(), "expected NaN at ({x}, {y}), got {t}");
        assert!(
            at(x, y)[3] < 1e-6,
            "outside pixel ({x}, {y}): {:?}",
            at(x, y)
        );
    }
    // Inside the cone the shader's t equals the oracle's (clamped to the
    // stop range by the pad extension).
    for (x, y) in [(33, 64), (35, 64), (80, 44)] {
        let t = radial_t(Point::new(x as f64 + 0.5, y as f64 + 0.5), &oracle);
        let want = t.clamp(0.0, 1.0) as f32;
        assert!(
            (at(x, y)[0] - want).abs() < 5e-2,
            "cone pixel ({x}, {y}) t={t}: {:?}",
            at(x, y)
        );
    }
}
}

split_test! {
/// Dropping the last `Font` clone frees the renderer's font state once no
/// installed content draws the font (#199): until then frames that
/// consult it still draw; afterwards the atlas's glyph cells are purged and
/// content installed later that names the id fails fast instead of silently
/// keeping the font alive.
fn dropping_a_font_frees_its_renderer_state() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    // A second font stays alive for the whole test so the baseline below
    // already carries the `commit_writes` lists a same-size text commit
    // retains — what the assertion compares is A's cells alone (#2711).
    let font_b = engine.font(font())?;
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let solid = |surface: &cherenkov::Surface<Gpu>| {
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| {
                c.fill(Rect::new(0.0, 0.0, 64.0, 64.0), WorkingColor::WHITE);
            }));
        });
    };
    let runs_b = text_runs(font_b.id(), 8, 24.0);
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.glyphs(runs_b[0].clone(), WorkingColor::WHITE);
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    solid(&surface);
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let without_glyphs = wait!(engine.memory())?.glyph_cache;
    // A is created after the baseline: everything it allocates is what
    // dropping it must give back.
    let font = engine.font(font())?;
    let font_id = font.id();
    let runs = text_runs(font_id, 8, 24.0);
    let text = |surface: &cherenkov::Surface<Gpu>| {
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| {
                c.glyphs(runs[0].clone(), WorkingColor::WHITE);
            }));
        });
    };
    text(&surface);
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert!(wait!(engine.memory())?.glyph_cache > without_glyphs, "glyph cells cached");
    drop(font);
    // Dirty the surface so the next frame re-lowers and consults the font.
    surface.clear_color(WorkingColor::new([0.0, 0.0, 0.0, 1.0]));
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert!(
        wait!(engine.memory())?.glyph_cache > without_glyphs,
        "the installed content still draws the font"
    );
    solid(&surface);
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(wait!(engine.memory())?.glyph_cache, without_glyphs, "font cells released");
    text(&surface);
    assert!(
        matches!(
            wait!(engine.render(cherenkov::FrameTime::now())),
            Err(RenderError::Font(_))
        ),
        "content installed after the font was freed"
    );
    Ok(())
}
}

split_test! {
/// Timestamp queries accumulate on the renderer and are returned once,
/// oldest first, by `finish_timings`.
fn finish_timings_returns_every_drawn_frame_once() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig {
        timestamps: true,
        ..GpuConfig::default()
    })) else {
        return Ok(());
    };
    // An adapter without timestamp queries (the Apple Paravirtual device
    // on hosted macOS runners) never reports GPU timing, by contract.
    if engine.info().timestamps == TimestampSupport::Unsupported {
        return Ok(());
    }
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let mut submitted = Vec::new();
    for frame in 0..3u8 {
        let color = [f32::from(frame) / 3.0, 0.0, 0.0, 1.0];
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| {
                c.fill(Rect::new(0.0, 0.0, 64.0, 64.0), WorkingColor::new(color));
            }));
        });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        submitted.push(engine.stats().frame.expect("a drawing render submits"));
    }
    // An idle render has no frame id and cannot contribute another timing.
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let second = engine.stats();
    assert_eq!(second.frame, None, "nothing dirty, nothing submitted");
    let timings = wait!(engine.finish_timings())?;
    assert_eq!(
        timings.iter().map(|t| t.frame).collect::<Vec<_>>(),
        submitted,
        "every drawn frame is timed exactly once in increasing order"
    );
    assert!(timings[0].gpu_seconds.is_some());
    assert!(
        timings[0].passes.iter().any(|p| p.name == "surface"),
        "per-pass timing survives the deferred resolve"
    );
    assert!(
        wait!(engine.finish_timings())?.is_empty(),
        "nothing is outstanding once every timing is reported"
    );
    Ok(())
}
}

split_test! {
/// With timestamps disabled `finish_timings` reports no timing — and the
/// render never allocates per-pass metadata only the timestamp path consumes.
fn timestamps_off_reports_no_passes() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(0.0, 0.0, 64.0, 64.0),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let stats = engine.stats();
    assert!(stats.frame.is_some());
    assert!(wait!(engine.finish_timings())?.is_empty());
    Ok(())
}
}

split_test! {
/// Re-rendering an unchanged scene creates no group-1 bind groups: the
/// second frame binds the views cached under (scratch generation, image
/// generation) rather than rebuilding them per encode.
fn bind_groups_are_reused_across_frames() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let record = |c: &mut cherenkov::Recorder| {
        c.fill(
            Rect::new(0.0, 0.0, 64.0, 64.0),
            WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
        );
        // An isolated group with overlapping contents forces a scratch
        // pass → a source-texture bind group.
        c.group(cherenkov::Group::new().opacity(0.5), |c| {
            c.fill(
                Rect::new(8.0, 8.0, 32.0, 32.0),
                WorkingColor::new([0.0, 0.0, 1.0, 1.0]),
            );
            c.fill(
                Rect::new(16.0, 16.0, 48.0, 48.0),
                WorkingColor::new([0.0, 1.0, 0.0, 1.0]),
            );
        });
    };
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| record(c)));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert!(
        engine.stats().bind_groups_created > 0,
        "the first frame builds the bind groups"
    );
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| record(c)));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(
        engine.stats().bind_groups_created,
        0,
        "an identical frame reuses the cached bind groups"
    );
    Ok(())
}
}

split_test! {
/// `Pressure::Moderate` evicts scratch/backdrop textures and cached plans; `Critical`
/// additionally returns the grow-only shared buffers to baseline —
/// `Engine::memory` shows the drop.
fn trim_releases_cached_memory() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    // Isolated group: needs a composition plan and grows the instance buffer.
    let scene = |c: &mut cherenkov::Recorder| {
        c.fill(
            Rect::new(0.0, 0.0, 64.0, 64.0),
            WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
        );
        c.group(cherenkov::Group::new().opacity(0.5), |c| {
            for i in 0..300 {
                c.fill(
                    Rect::new(f64::from(i % 20), f64::from(i % 20), 60.0, 60.0),
                    WorkingColor::new([0.0, 0.0, 1.0, 0.5]),
                );
            }
        });
    };
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| scene(c)));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let before = wait!(engine.memory())?;
    engine.trim(cherenkov::Pressure::Moderate);
    let moderate = wait!(engine.memory())?;
    assert!(
        moderate.gpu.0 + moderate.cpu.0 < before.gpu.0 + before.cpu.0,
        "Moderate evicts temporary textures and plans: {} → {}",
        before.gpu.0 + before.cpu.0,
        moderate.gpu.0 + moderate.cpu.0
    );
    // Re-render so the instance buffer grows back, then trim hard.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| scene(c)));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    engine.trim(cherenkov::Pressure::Critical);
    let critical = wait!(engine.memory())?;
    assert!(
        critical.gpu.0 <= moderate.gpu.0,
        "Critical also frees buffers: {} → {}",
        moderate.gpu.0,
        critical.gpu.0
    );
    // The engine still renders correctly afterwards — this encode runs
    // against the shrunk buffers and regrown scratch.
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| scene(c)));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let rb = wait!(surface.readback())?;
    assert!(
        rb.pixels[20 * 64 + 30][3] > 0.5,
        "post-trim frame still draws"
    );
    Ok(())
}
}

split_test! {
/// `render` returns `Next::Idle` until animation scheduling exists —
/// the contract the `Next::At` variant's docs state.
fn render_returns_idle() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(0.0, 0.0, 64.0, 64.0),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
        }));
    });
    assert_eq!(
        wait!(engine.render(cherenkov::FrameTime::now()))?,
        cherenkov::Next::Idle
    );
    assert_eq!(engine.stats().surface_pixels, 64 * 64);
    assert_eq!(engine.stats().damaged_surface_pixels, 64 * 64);
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(engine.stats().damaged_surface_pixels, 0);
    Ok(())
}
}

split_test! {
/// A zero-size surface is rejected synchronously.
fn a_zero_size_surface_is_an_error() {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return;
    };
    for size in [(0, 64), (64, 0), (0, 0)] {
        let result = wait!(engine.surface(Offscreen::new(size, OffscreenFormat::LinearF16), || {}));
        assert!(
            matches!(result, Err(SurfaceError::ZeroSize)),
            "{size:?}: {result:?}"
        );
    }
}
}

split_test! {
/// Two surfaces dirtied in one frame lower on parallel workers — shared
/// glyph-atlas and font caches included — and each still renders its own
/// content correctly.
fn two_dirty_surfaces_lower_in_parallel() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let font = engine.font(font())?;
    let red = wait!(make(&engine, font.id(), WorkingColor::new([1.0, 0.0, 0.0, 1.0])))?;
    let blue = wait!(make(&engine, font.id(), WorkingColor::new([0.0, 0.0, 1.0, 1.0])))?;
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let pa = wait!(red.readback())?.pixels;
    let pb = wait!(blue.readback())?.pixels;
    // Center pixel of the 8..56 fill rect, row-major.
    let center = 32 * 64 + 32;
    assert!(
        pa[center][0] > 0.9,
        "red surface red channel: {:?}",
        pa[center]
    );
    assert!(
        pb[center][2] > 0.9,
        "blue surface blue channel: {:?}",
        pb[center]
    );
    Ok(())
}
}

split_test! {
/// Reflecting a symmetric shape must preserve its fractional edge coverage.
fn reflected_shape_preserves_antialiasing() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::kurbo::{Affine, Circle};

    let engine = wait!(Engine::<Gpu>::new(GpuConfig::default()))?;
    let normal = wait!(engine.surface(Offscreen::new((32, 32), OffscreenFormat::LinearF16), || {}))?;
    let reflected = wait!(engine.surface(Offscreen::new((32, 32), OffscreenFormat::LinearF16), || {}))?;
    for (surface, transform) in [
        (&normal, Affine::IDENTITY),
        (&reflected, Affine::new([-1.0, 0.0, 0.0, 1.0, 32.0, 0.0])),
    ] {
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|recorder| {
                recorder.transform(transform, |recorder| {
                    recorder.fill(Circle::new((16.0, 16.0), 9.25), WorkingColor::WHITE);
                });
            }));
        });
    }
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let normal = wait!(normal.readback())?;
    let reflected = wait!(reflected.readback())?;
    assert!(
        normal
            .pixels
            .iter()
            .any(|pixel| pixel[3] > 0.0 && pixel[3] < 1.0)
    );
    for (index, (normal, reflected)) in normal.pixels.iter().zip(&reflected.pixels).enumerate() {
        assert!(
            (normal[3] - reflected[3]).abs() < 0.001,
            "reflection changed edge coverage at pixel {index}: {} vs {}",
            normal[3],
            reflected[3]
        );
    }
    Ok(())
}
}

split_test! {
/// Steady-state direct native single-pass encoding must match the initial wgpu
/// pass bit-for-bit across sharp rects, glyphs, rounded rects, and analytic
/// strokes.
fn steady_fast_pass_matches_initial_frame_exactly() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::kurbo::{BezPath, RoundedRect};
    use cherenkov::Stroke;

    let Some(engine) = wait!(engine(GpuConfig::default())) else {
        return Ok(());
    };
    let font = engine.font(font())?;
    let font_id = font.id();

    for case in 0..3 {
        let record_case = |surface: &cherenkov::Surface<Gpu>| {
            surface.record(|recorder| match case {
                // Sharp rect (<25% area so painter path) + glyph run -> `fs_simple_rect`.
                0 => {
                    recorder.fill(
                        Rect::new(4.0, 4.0, 28.0, 28.0),
                        WorkingColor::new([0.85, 0.25, 0.15, 1.0]),
                    );
                    for run in text_runs(font_id, 16, 12.0) {
                        recorder.glyphs(run, WorkingColor::WHITE);
                    }
                }
                // Analytic polyline stroke + sharp rect -> `fs_partial_analytic_rect`.
                1 => {
                    let mut stroke_path = BezPath::new();
                    stroke_path.move_to((4.5, 48.5));
                    stroke_path.line_to((28.5, 16.5));
                    stroke_path.line_to((59.5, 52.5));
                    recorder.fill(
                        Rect::new(6.0, 6.0, 26.0, 26.0),
                        WorkingColor::new([0.08, 0.12, 0.18, 1.0]),
                    );
                    recorder.stroke(
                        stroke_path,
                        Stroke::new(2.5),
                        WorkingColor::new([0.2, 0.9, 0.5, 1.0]),
                    );
                }
                // Rounded rect + glyph run -> `fs_main` (general shape).
                _ => {
                    recorder.fill(
                        RoundedRect::new(4.0, 4.0, 28.0, 28.0, 6.0),
                        WorkingColor::new([0.2, 0.5, 0.8, 1.0]),
                    );
                    for run in text_runs(font_id, 16, 12.0) {
                        recorder.glyphs(run, WorkingColor::WHITE);
                    }
                }
            })
        };

        // Warm the glyph atlas on `ref_surf` (Frame 0, normal wgpu path).
        let ref_surf = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
        let ref_content = record_case(&ref_surf);
        ref_surf.update(|tx| {
            tx[ref_surf.root()].content(ref_content);
        });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        let expected = wait!(ref_surf.readback())?;

        // Render Frame 0 with full-surface green fill (normal wgpu -> marks surface Ready),
        // then Frame 1 with `record_case` (direct native fast pass) and verify bit-exactness.
        let fast_surf = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
        let c0 = fast_surf.record(|recorder| {
            recorder.fill(
                Rect::new(0.0, 0.0, 64.0, 64.0),
                WorkingColor::new([0.0, 0.9, 0.0, 1.0]),
            );
        });
        fast_surf.update(|tx| {
            tx[fast_surf.root()].content(c0);
        });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        let c1 = record_case(&fast_surf);
        fast_surf.update(|tx| {
            tx[fast_surf.root()].content(c1);
        });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        let actual = wait!(fast_surf.readback())?;
        let first_diff = expected
            .pixels
            .iter()
            .zip(&actual.pixels)
            .enumerate()
            .find(|(_, (a, b))| a.map(f32::to_bits) != b.map(f32::to_bits));
        assert!(
            first_diff.is_none(),
            "fast pass case {case} differed from initial wgpu frame: first_diff={first_diff:?}, center expected={:?} actual={:?}",
            expected.pixels[32 * 64 + 32],
            actual.pixels[32 * 64 + 32],
        );
    }
    Ok(())
}
}
