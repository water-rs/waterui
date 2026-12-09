//! Integration tests for the GPU backend. They skip when no GPU adapter is
//! available, which CI may not have.

use cherenkov::kurbo::{BezPath, Rect};
use cherenkov::{
    __engine_block as block, __engine_fn as split_fn, __engine_test as split_test,
    __engine_wait as wait,
};
use cherenkov::{Draw, WorkingColor};
use cherenkov::{Engine, EngineError, Next, Offscreen, OffscreenFormat, SurfaceError};
use cherenkov_gpu::interop::{SharedDevice, wgpu};
use cherenkov_gpu::{Gpu, GpuConfig};
use cherenkov_oracle::F32Image;
use cherenkov_oracle::metrics::{assert_close, assert_images_match};

split_fn! {
fn render_card(
    engine: &Engine<Gpu>,
    alpha: f32,
) -> Result<cherenkov::Readback, Box<dyn std::error::Error>> {
    let surface = wait!(engine.surface(Offscreen::new((128, 128), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            let card = Rect::new(24., 24., 104., 104.);
            c.shadow(
                card,
                cherenkov::Shadow::new(6.0, WorkingColor::new([0., 0., 0., 1.]))
                    .offset((2., 3.)),
            );
            c.fill(card, WorkingColor::new([0.9, 0.3, 0.1, alpha]));
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    Ok(wait!(surface.readback())?)
}
}

split_fn! {
/// An engine, or `None` when no adapter exists.
fn engine() -> Option<Engine<Gpu>> {
    match wait!(Engine::new(GpuConfig::default())) {
        Ok(engine) => Some(engine),
        Err(EngineError::Backend(_)) => None,
        Err(e) => panic!("engine init failed: {e}"),
    }
}
}

split_test! {
fn a_red_rect_renders_and_reads_back() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(8., 8., 56., 56.),
                WorkingColor::new([1., 0., 0., 1.]),
            );
        }));
    });
    let next = wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(next, Next::Idle);
    let readback = wait!(surface.readback())?;
    let px = |x: u32, y: u32| readback.pixels[(y * readback.width + x) as usize];
    let [r, g, b, a] = px(32, 32);
    assert!(
        (r - 1.0).abs() < 1e-2 && g.abs() < 1e-2 && b.abs() < 1e-2 && (a - 1.0).abs() < 1e-2,
        "center pixel: {r} {g} {b} {a}"
    );
    assert_close(&px(2, 2), &[0.0_f32; 4]);
    Ok(())
}
}

split_test! {
/// Pushing a layer under its own subtree — the surface root under a
/// descendant included — would close a cycle the lowering recursion
/// cannot escape; the commit must reject the op. It is a contract
/// violation: a debug build panics on the render thread, a release build
/// refuses the attachment and renders the acyclic tree.
fn a_cyclic_layer_tree_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((8, 8), OffscreenFormat::LinearF16), || {}))?;
    let a = surface.layer();
    let b = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&a);
        tx[&a].push(&b);
        tx[&b].push(&a);
    });
    // The shared tree refuses the cycle before lowering can recurse into it.
    if cfg!(debug_assertions) {
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = wait!(engine.render(cherenkov::FrameTime::now()));
        }))
        .is_err();
        assert!(panicked, "cyclic layer tree must panic in debug builds");
    } else {
        wait!(engine.render(cherenkov::FrameTime::now()))?;
    }
    Ok(())
}
}

split_test! {
fn a_path_fill_renders() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let mut path = BezPath::new();
    path.move_to((4., 4.));
    path.curve_to((20., 60.), (44., 60.), (60., 4.));
    path.close_path();
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(path, WorkingColor::new([1., 0., 0., 1.]));
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let readback = wait!(surface.readback())?;
    let [r, ..] = readback.pixels[(30 * readback.width + 30) as usize];
    assert!(r > 0.5, "interior pixel: {r}");
    Ok(())
}
}

split_test! {
fn a_path_shadow_renders() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let mut path = BezPath::new();
    path.move_to((4., 4.));
    path.curve_to((20., 60.), (44., 60.), (60., 4.));
    path.close_path();
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.shadow(
                path.clone(),
                cherenkov::Shadow::new(4.0, WorkingColor::new([0., 0., 0., 1.])),
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let readback = wait!(surface.readback())?;
    let mut scene = cherenkov_scene::Scene::new(
        64,
        64,
        cherenkov_scene::Color::new(cherenkov_scene::ColorSpace::LinearP3, [0.; 4]),
    );
    scene
        .root
        .items
        .push(cherenkov_scene::Item::Draw(cherenkov_scene::Draw::Shadow {
            shape: cherenkov_scene::Shape::Path { path },
            blur_sigma: 4.0,
            spread: 0.0,
            offset: [0.0; 2],
            color: cherenkov_scene::Color::new(
                cherenkov_scene::ColorSpace::LinearP3,
                [0., 0., 0., 1.],
            ),
        }));
    let expected =
        cherenkov_oracle::Renderer::new(64, 64).render(&scene, std::path::Path::new("."))?;
    // Compare the whole premultiplied image, including the blur fringe and
    // transparent exterior, against independent f64 coverage/convolution.
    for (index, (actual, expected)) in readback.pixels.iter().zip(expected.pixels).enumerate() {
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 0.005,
                "pixel {index}: {actual} != oracle {expected}"
            );
        }
    }
    Ok(())
}
}

split_test! {
/// Two dirty surfaces sharing one frame: the second surface lowers far
/// more instances than the initial instance buffer holds, forcing a grow
/// that must preserve the first surface's upload.
fn an_earlier_surfaces_uploads_survive_a_shared_buffer_grow()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let small = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    let big = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    small.update(|tx| {
        tx[small.root()].content(small.record(|c| {
            c.fill(
                Rect::new(8., 8., 56., 56.),
                WorkingColor::new([1., 0., 0., 1.]),
            );
        }));
    });
    big.update(|tx| {
        tx[big.root()].content(big.record(|c| {
            // 3000 4×4 green rects in a grid — far past the 16-instance
            // initial buffer.
            for i in 0..3000u32 {
                let x = f64::from(i % 55) * 1.0;
                let y = f64::from(i / 55) * 1.0;
                if y > 60.0 {
                    break;
                }
                c.fill(
                    Rect::new(x, y, x + 0.5, y + 0.5),
                    WorkingColor::new([0., 1., 0., 1.]),
                );
            }
        }));
    });
    let next = wait!(engine.render(cherenkov::FrameTime::now()))?;
    assert_eq!(next, Next::Idle);
    let small_rb = wait!(small.readback())?;
    let [r, g, b, a] = small_rb.pixels[(32 * small_rb.width + 32) as usize];
    assert!(
        (r - 1.0).abs() < 1e-2 && g.abs() < 1e-2 && b.abs() < 1e-2 && (a - 1.0).abs() < 1e-2,
        "first surface's pixel must still be red: {r} {g} {b} {a}"
    );
    let big_rb = wait!(big.readback())?;
    let [r, g, b, a] = big_rb.pixels[(4 * big_rb.width + 4) as usize];
    // 0.5-wide rects cover the pixel partially; green is what matters.
    assert!(
        g > 0.1 && r < 0.1,
        "second surface must render green: {r} {g} {b} {a}"
    );
    Ok(())
}
}

split_test! {
/// Sixty timed frames of a text-and-fill scene that grows the atlas and the
/// shared buffers: every frame must finish within the wait bound, and when
/// the adapter samples timestamps the whole-frame GPU time must come back
/// alongside the per-pass ones (pass-boundary timestamps only).
fn many_timed_frames_complete_with_whole_frame_gpu_time() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(engine) = wait!(timed_engine(wgpu::Backends::all())) else {
        return Ok(());
    };
    wait!(many_timed_frames(&engine))
}
}

split_test! {
/// The Metal-only counterpart: macOS always has a Metal adapter, so this
/// fails rather than skips when it is missing. Apple GPUs sample only at
/// stage boundaries, which the pass-boundary timestamps rely on.
#[cfg(target_os = "macos")]
fn metal_times_many_frames_at_pass_boundaries() -> Result<(), Box<dyn std::error::Error>> {
    let engine = wait!(timed_engine(wgpu::Backends::METAL)).expect("a Metal adapter");
    assert_eq!(engine.info().backend, "Metal", "{:?}", engine.info());
    wait!(many_timed_frames(&engine))
}
}

split_fn! {
/// A timestamping engine on `backends` with a short wait bound, or `None`
/// when they have no adapter.
fn timed_engine(backends: wgpu::Backends) -> Option<Engine<Gpu>> {
    match wait!(Engine::new(GpuConfig {
        backends,
        timestamps: true,
        wait_timeout: std::time::Duration::from_secs(20),
        ..GpuConfig::default()
    })) {
        Ok(engine) => Some(engine),
        Err(EngineError::Backend(_)) => None,
        Err(e) => panic!("engine init failed: {e}"),
    }
}
}

split_fn! {
fn many_timed_frames(engine: &Engine<Gpu>) -> Result<(), Box<dyn std::error::Error>> {
    let timed = engine.info().timestamps != cherenkov_gpu::TimestampSupport::Unsupported;
    let font = engine.font(cherenkov::FontSource::bytes(std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../scenes/fonts/NotoSans.ttf"
    ))?))?;
    let surface = wait!(engine.surface(Offscreen::new((256, 256), OffscreenFormat::LinearF16), || {}))?;
    let mut submitted = Vec::new();
    for frame in 0..60u32 {
        // A different glyph size each frame keeps rasterising new atlas
        // entries so the atlas grows and eventually clears.
        let run = cherenkov::GlyphRun {
            font: font.id(),
            size: 12.0 + f32::from(u16::try_from(frame)?),
            coords: Vec::new().into(),
            glyphs: (0..40u16)
                .map(|i| cherenkov::Glyph {
                    id: 1 + (u32::from(i) + frame) % 60,
                    x: f32::from(i % 10) * 24.0,
                    y: f32::from(i / 10).mul_add(50.0, 40.0),
                    transform: None,
                })
                .collect::<Vec<_>>()
                .into(),
            style: cherenkov::GlyphStyle::Fill,
        };
        surface.update(|tx| {
            tx[surface.root()].content(surface.record(|c| {
                for i in 0..2000u32 {
                    let x = f64::from(i % 50) * 5.0;
                    let y = f64::from(i / 50) * 6.0;
                    c.fill(
                        Rect::new(x, y, x + 4.0, y + 4.0),
                        WorkingColor::new([0., 1., 0., 1.]),
                    );
                }
                c.glyphs(run.clone(), WorkingColor::WHITE);
            }));
        });
        let next = wait!(engine.render(cherenkov::FrameTime::now()))?;
        assert_eq!(next, Next::Idle, "frame {frame}");
        let stats = engine.stats();
        assert!(stats.passes > 0, "frame {frame} drew nothing: {stats:?}");
        submitted.push(stats.frame.expect("a drawing render submits"));
    }
    let timings = wait!(engine.finish_timings())?;
    assert!(
        wait!(engine.finish_timings())?.is_empty(),
        "timings are consumed once"
    );
    assert_eq!(wait!(engine.render(cherenkov::FrameTime::now()))?, Next::Idle);
    let idle = engine.stats();
    assert!(idle.frame.is_none(), "{idle:?}");
    if timed {
        // Every submitted frame's timing arrives exactly once, in order,
        // tagged with its frame, and spans that frame's passes.
        assert_eq!(
            timings.iter().map(|t| t.frame).collect::<Vec<_>>(),
            submitted,
            "every frame is timed once, in order"
        );
        for timing in &timings {
            // Partial clearing and drawing can use separate physical passes,
            // but their shared timestamp bracket is one surface interval.
            assert_eq!(timing.passes.len(), 1, "{timing:?}");
            assert_eq!(timing.passes[0].name, "surface", "{timing:?}");
            let gpu = timing.gpu_seconds.expect("the frame's timestamps increase");
            let spanned: f64 = timing
                .passes
                .iter()
                .map(|p| p.gpu_seconds.expect("the pass's timestamps increase"))
                .sum();
            assert!(
                gpu > 0.0 && gpu >= spanned * 0.99,
                "{:?}: whole frame {gpu}s must span its passes {spanned}s",
                timing.frame
            );
        }
    } else {
        assert!(timings.is_empty());
    }
    let readback = wait!(surface.readback())?;
    let [r, g, ..] = readback.pixels[(2 * readback.width + 2) as usize];
    assert!(g > 0.5 && r < 0.1, "fills must still render: {r} {g}");
    Ok(())
}
}

split_test! {
/// A `Shadow` immediately followed by an opaque solid fill of the same
/// shape lowers to up-to-four border quads: the covered interior is
/// skipped. An opaque card's result must be pixel-identical outside the
/// card and within fill-alpha error inside, vs the same card whose fill
/// is alpha 0.999 (which disables the split).
fn a_shadow_under_an_opaque_fill_loses_only_its_interior() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let split = wait!(render_card(&engine, 1.0))?;
    let whole = wait!(render_card(&engine, 0.999))?;
    for y in 0..whole.height {
        for x in 0..whole.width {
            let i = (y * whole.width + x) as usize;
            let inside = (24.0..=104.0).contains(&(f64::from(x) + 0.5))
                && (24.0..=104.0).contains(&(f64::from(y) + 0.5));
            // Strips vs one quad interpolate `local` over different
            // corners, so coverage can round one f16 ulp (~1e-3 at 1.0)
            // either way; 2e-3 bounds that while still catching a
            // missed or doubled rasterization region.
            let tol = if inside { 1e-2 } else { 2e-3 };
            for c in 0..4 {
                let d = (split.pixels[i][c] - whole.pixels[i][c]).abs();
                assert!(
                    d <= tol,
                    "pixel ({x},{y}) ch {c}: split {} vs whole {}",
                    split.pixels[i][c],
                    whole.pixels[i][c]
                );
            }
        }
    }
    Ok(())
}
}

split_test! {
/// A large axis-aligned box fill lowers to one `KIND_SPAN` interior plus
/// border quads: sampled pixels must equal the analytic gradient, and an
/// edge pixel must still show partial coverage.
fn a_large_fill_spans_its_interior() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let surface = wait!(engine.surface(Offscreen::new((320, 320), OffscreenFormat::LinearF16), || {}))?;
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(10.5, 10.5, 309.5, 309.5),
                cherenkov::LinearGradient::new((10., 0.), (310., 0.))
                    .stop(0.0, WorkingColor::new([1., 0., 0., 1.]))
                    .stop(1.0, WorkingColor::new([0., 0., 1., 1.])),
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let readback = wait!(surface.readback())?;
    let px = |x: u32, y: u32| readback.pixels[(y * readback.width + x) as usize];
    for (px_x, px_y) in [
        (40u32, 160u32),
        (160, 160),
        (280, 160),
        (160, 40),
        (160, 280),
    ] {
        let [red, green, blue, alpha] = px(px_x, px_y);
        let frac = (f64::from(px_x) - 10.0 + 0.5) / 300.0;
        assert!(
            (f64::from(red) - (1.0 - frac)).abs() < 1.0 / 255.0
                && f64::from(green) < 1.0 / 255.0
                && (f64::from(blue) - frac).abs() < 1.0 / 255.0
                && (f64::from(alpha) - 1.0).abs() < 1.0 / 255.0,
            "pixel ({px_x},{px_y}): {red} {green} {blue} {alpha}, expected frac {frac}"
        );
    }
    // Pixel x == 10 has its centre on the rect's left edge (10.5): it is
    // half-covered by antialiasing.
    let [.., edge_a] = px(10, 160);
    assert!(
        edge_a > 0.05 && edge_a < 0.95,
        "edge pixel must be partially covered: {edge_a}"
    );
    Ok(())
}
}

split_test! {
/// Per-variant pipelines: a frame with shadow strips, a solid fill, a
/// clipped gradient fill, and a glyph run must emit ranges for at least
/// the Simple/Shadow/Full variants — while the pixels stay correct.
fn variants_split_ranges_but_not_pixels() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let font = engine.font(cherenkov::FontSource::bytes(std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../scenes/fonts/NotoSans.ttf"
    ))?))?;
    let surface = wait!(engine.surface(Offscreen::new((128, 96), OffscreenFormat::LinearF16), || {}))?;
    let run = cherenkov::GlyphRun {
        font: font.id(),
        size: 24.0,
        coords: Vec::new().into(),
        glyphs: vec![cherenkov::Glyph {
            id: 1,
            x: 32.0,
            y: 88.0,
            transform: None,
        }]
        .into(),
        style: cherenkov::GlyphStyle::Fill,
    };
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            let card = Rect::new(8., 8., 56., 56.);
            c.shadow(
                card,
                cherenkov::Shadow::new(3.0, WorkingColor::new([0., 0., 0., 1.])).offset((2., 2.)),
            );
            c.fill(card, WorkingColor::new([1., 0., 0., 1.]));
            c.clip(Rect::new(80., 8., 120., 56.), |c| {
                c.fill(
                    Rect::new(80., 8., 128., 56.),
                    cherenkov::LinearGradient::new((80., 0.), (128., 0.))
                        .stop(0.0, WorkingColor::new([1., 0., 0., 1.]))
                        .stop(1.0, WorkingColor::new([0., 0., 1., 1.])),
                );
            });
            c.glyphs(run, WorkingColor::WHITE);
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    let stats = engine.stats();
    assert!(
        stats.pipeline_switches >= 2 && stats.draws >= 3,
        "expected variant-split ranges: {stats:?}"
    );
    let readback = wait!(surface.readback())?;
    let px = |x: u32, y: u32| readback.pixels[(y * readback.width + x) as usize];
    assert_close(&px(32, 32), &[1.0_f32, 0.0, 0.0, 1.0]);
    let [r, g, b, a] = px(100, 30);
    let t = (100.5 - 80.0) / 48.0;
    assert!(
        (f64::from(r) - (1.0 - t)).abs() < 1.0 / 255.0
            && f64::from(g) < 1.0 / 255.0
            && (f64::from(b) - t).abs() < 1.0 / 255.0
            && (f64::from(a) - 1.0).abs() < 1.0 / 255.0,
        "gradient under clip at (100,30): {r} {g} {b} {a}, t {t}"
    );
    assert_close(&px(125, 80), &[0.0_f32; 4]);
    Ok(())
}
}

split_test! {
fn retained_painter_commands_follow_content_revisions() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    let actual = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
    // Same command layout with new instance data, buffer growth, fewer
    // commands, and an empty pass must all agree with a fresh recording.
    for (count, color) in [(1, [1., 0., 0., 1.]), (1, [0., 1., 0., 1.]),
        (96, [0., 0., 1., 0.5]), (2, [1., 1., 0., 1.]), (0, [0.; 4]), (3, [1.; 4])] {
        let record = |c: &mut cherenkov::Recorder| {
            for index in 0..count {
                let x = f64::from(index % 4).mul_add(12.0, 8.0);
                let y = f64::from((index / 4) % 4).mul_add(12.0, 8.0);
                let rect = Rect::new(x, y, x + 6.0, y + 6.0);
                c.shadow(rect, cherenkov::Shadow::new(1.0, WorkingColor::new([0., 0., 0., 0.5])));
                c.fill(rect, WorkingColor::new(color));
            }
        };
        actual.update(|tx| { tx[actual.root()].content(actual.record(record)); });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        let rendered = wait!(actual.readback())?;
        let fresh = wait!(engine.surface(Offscreen::new((64, 64), OffscreenFormat::LinearF16), || {}))?;
        fresh.update(|tx| { tx[fresh.root()].content(fresh.record(record)); });
        wait!(engine.render(cherenkov::FrameTime::now()))?;
        let fresh = wait!(fresh.readback())?;
        assert_images_match(&F32Image::from(rendered), &F32Image::from(fresh));
    }
    Ok(())
}
}

/// The readback of a ramp and its two ends, or the error creating its
/// surface.
type Ramp = Result<(cherenkov::Readback, f32, f32), SurfaceError>;

split_fn! {
/// A `LinearF32` surface of `engine` holding a ramp across one f16 step
/// above 0.5.
fn sub_f16_ramp(engine: &Engine<Gpu>) -> Result<Ramp, Box<dyn std::error::Error>> {
    // f16 holds no value strictly between these two.
    let (low, high) = (0.5_f32, 0.5 + 2_f32.powi(-11));
    let surface =
        match wait!(engine.surface(Offscreen::new((64, 4), OffscreenFormat::LinearF32), || {})) {
            Ok(surface) => surface,
            Err(error) => return Ok(Err(error)),
        };
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|c| {
            c.fill(
                Rect::new(0., 0., 64., 4.),
                cherenkov::LinearGradient::new((0., 0.), (64., 0.))
                    .stop(0.0, WorkingColor::new([low, low, low, 1.]))
                    .stop(1.0, WorkingColor::new([high, high, high, 1.])),
            );
        }));
    });
    wait!(engine.render(cherenkov::FrameTime::now()))?;
    Ok(Ok((wait!(surface.readback())?, low, high)))
}
}

split_test! {
/// A `LinearF32` target stores what the engine computed: a ramp whose
/// steps are finer than f16 reads back at f32 precision. A device that
/// cannot blend into or filter `Rgba32Float` refuses the surface by
/// naming the missing features — here a host device opened without them
/// — and never renders it in another format.
fn a_linear_f32_target_keeps_values_finer_than_f16() -> Result<(), Box<dyn std::error::Error>> {
    let Some(engine) = wait!(engine()) else {
        return Ok(());
    };
    match wait!(sub_f16_ramp(&engine))? {
        Ok((readback, low, high)) => {
            let span = f64::from(high - low);
            // Edge coverage is computed from the vertex-interpolated local
            // position, whose precision the rasterizer does not guarantee:
            // WARP places the last column's centre 2^-19 past 63.5, so the
            // pixel-aligned right edge covers it 0.9999981. That is f32
            // noise, far below an f16 step (2^-11), so alpha is held to the
            // same bound as the colour.
            for x in 0..readback.width {
                let [red, .., alpha] = readback.pixels[(readback.width + x) as usize];
                let want = f64::from(low) + span * (f64::from(x) + 0.5) / 64.0;
                assert!(
                    (f64::from(red) - want).abs() < span / 16.0 && (f64::from(alpha) - 1.0).abs() < span / 16.0,
                    "pixel {x}: {red} {alpha}, expected {want}"
                );
            }
            let finer = readback.pixels[..readback.width as usize]
                .iter()
                .filter(|px| half::f16::from_f32(px[0]).to_f32().to_bits() != px[0].to_bits())
                .count();
            assert!(
                finer > readback.width as usize / 2,
                "only {finer} pixels hold a value f16 cannot: the target stored f16"
            );
        }
        Err(error) => assert!(
            matches!(&error, SurfaceError::UnsupportedFormat { format: OffscreenFormat::LinearF32, missing } if !missing.is_empty()),
            "unexpected surface error: {error}"
        ),
    }
    let (instance, adapter, device, queue) = wait!(plain_device())?;
    let engine = wait!(Engine::<Gpu>::new(GpuConfig {
        device: Some(SharedDevice {
            instance,
            adapter,
            device,
            queue,
        }),
        ..GpuConfig::default()
    }))?;
    let error = wait!(sub_f16_ramp(&engine))?
        .expect_err("a device without float32 features renders no LinearF32 target");
    assert!(
        matches!(&error, SurfaceError::UnsupportedFormat { format: OffscreenFormat::LinearF32, missing } if missing.contains("FLOAT32_BLENDABLE") && missing.contains("FLOAT32_FILTERABLE")),
        "unexpected surface error: {error}"
    );
    Ok(())
}
}

split_fn! {
/// A host device opened with only what the engine requires
/// (`PASSTHROUGH_SHADERS` for its precompiled shaders, issue #57): no
/// float32 features.
fn plain_device()
-> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue), Box<dyn std::error::Error>> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = block!(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))?;
    let required_features = match adapter.get_info().backend {
        wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12 => {
            wgpu::Features::PASSTHROUGH_SHADERS
        }
        _ => wgpu::Features::empty(),
    };
    let (device, queue) = block!(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: required_features | wgpu::Features::SHADER_F16,
        ..wgpu::DeviceDescriptor::default()
    }))?;
    Ok((instance, adapter, device, queue))
}
}

#[cfg(not(target_arch = "wasm32"))]
#[expect(
    clippy::cast_precision_loss,
    reason = "small modular loop indices fit exactly in f32"
)]
fn record_parallel_stream_batch(c: &mut cherenkov::Recorder, seed: u32, count: u32) {
    use cherenkov::kurbo::{Affine, Ellipse, Line, Point, Stroke, Vec2};
    c.transform(
        cherenkov::Fixed(Affine::translate(Vec2::new(0.0, 0.0))),
        |c| {
            for i in 0..count {
                let k = seed.wrapping_mul(131) + i;
                let x = 8.0 + f64::from((k * 17) % 112);
                let y = 8.0 + f64::from((k * 29) % 112);
                let color = WorkingColor::new([
                    ((k % 5) as f32 + 1.0) * 0.18,
                    (((k / 5) % 5) as f32 + 1.0) * 0.16,
                    (((k / 25) % 5) as f32 + 1.0) * 0.17,
                    1.0,
                ]);
                match i % 4 {
                    0 => {
                        // Mix horizontal, vertical (`rot = pi/2`), and angled ellipses.
                        let (rx, ry, rot) = match (i / 4) % 3 {
                            0 => (6.0, 3.0, 0.0),
                            1 => (3.0, 7.0, 0.0),
                            _ => (6.0, 2.5, 0.6),
                        };
                        c.fill(
                            cherenkov::Fixed(Ellipse::new((x, y), (rx, ry), rot)),
                            cherenkov::Fixed(color),
                        );
                    }
                    1 => {
                        let mut path = BezPath::new();
                        path.move_to(Point::new(x, y - 4.0));
                        path.line_to(Point::new(x + 4.5, y + 3.0));
                        path.line_to(Point::new(x - 4.5, y + 3.0));
                        path.close_path();
                        c.fill(cherenkov::Fixed(path), cherenkov::Fixed(color));
                    }
                    2 => {
                        c.stroke(
                            cherenkov::Fixed(Line::new((x - 5.0, y - 2.0), (x + 5.0, y + 2.5))),
                            cherenkov::Fixed(Stroke::new(1.5)),
                            cherenkov::Fixed(color),
                        );
                    }
                    _ => {
                        let mut poly = BezPath::new();
                        poly.move_to(Point::new(x - 5.0, y));
                        poly.line_to(Point::new(x, y - 3.5));
                        poly.line_to(Point::new(x + 5.0, y + 1.5));
                        c.stroke(
                            cherenkov::Fixed(poly),
                            cherenkov::Fixed(Stroke::new(1.5)),
                            cherenkov::Fixed(color),
                        );
                    }
                }
            }
        },
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn parallel_streaming_matches_retained() -> Result<(), Box<dyn std::error::Error>> {
    use cherenkov::kurbo::RoundedRect;

    let Some(engine) = engine() else {
        return Ok(());
    };

    // 1. Multi-layer sibling streaming (4 streamed layers + 1 fallback layer, >= 4096 cmds).
    let surface = engine.surface(
        Offscreen::new((128, 128), OffscreenFormat::LinearF16),
        || {},
    )?;
    let layers: Vec<_> = (0..5).map(|_| surface.layer()).collect();
    surface.update(|tx| {
        for layer in &layers {
            tx[surface.root()].push(layer);
        }
    });
    let mut retained_multi = None;
    for frame in 0..4_u32 {
        surface.update(|tx| {
            for (idx, layer) in layers.iter().enumerate() {
                tx[layer].record(|c| {
                    if idx == 2 {
                        // Forces the mixed-fallback path in `try_stream_children_parallel`.
                        c.fill(
                            RoundedRect::new(20.0, 20.0, 108.0, 108.0, 12.0),
                            WorkingColor::new([0.2, 0.4, 0.7, 1.0]),
                        );
                    } else {
                        record_parallel_stream_batch(
                            c,
                            u32::try_from(idx).expect("5 layers"),
                            1100,
                        );
                    }
                });
            }
        });
        engine.render(cherenkov::FrameTime::now())?;
        if frame == 0 {
            retained_multi = Some(F32Image::from(surface.readback()?));
        }
    }
    let streamed_multi = F32Image::from(surface.readback()?);
    assert_images_match(
        retained_multi.as_ref().expect("frame 0 captured"),
        &streamed_multi,
    );

    // 2. Single-layer chunked streaming (>= 4096 cmds under outer BeginTransform).
    let single = engine.surface(
        Offscreen::new((128, 128), OffscreenFormat::LinearF16),
        || {},
    )?;
    let mut retained_single = None;
    for frame in 0..4_u32 {
        single.update(|tx| {
            tx[single.root()].record(|c| {
                record_parallel_stream_batch(c, 7, 4400);
            });
        });
        engine.render(cherenkov::FrameTime::now())?;
        if frame == 0 {
            retained_single = Some(F32Image::from(single.readback()?));
        }
    }
    let streamed_single = F32Image::from(single.readback()?);
    assert_images_match(
        retained_single.as_ref().expect("frame 0 captured"),
        &streamed_single,
    );
    Ok(())
}
