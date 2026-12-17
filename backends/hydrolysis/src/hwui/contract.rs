//! The Rust half of the command-buffer contract test: a fixed set of scenes
//! encoded at test time, together covering every opcode. With
//! `HWUI_CONTRACT_DIR` set, each frame's bytes go to `<scene>-<frame>.bin`
//! and the scene's event log to `<scene>.log`; the JVM `ContractTest`
//! decodes those bytes and requires the same log. Nothing encoded is
//! committed.

use std::collections::BTreeSet;
use std::f64::consts::TAU;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cherenkov_record::color::WorkingColor;
use cherenkov_record::kurbo::{
    Affine, BezPath, Circle, Line, Point, Rect, RoundedRect, Stroke, Vec2,
};
use cherenkov_record::{
    BlendMode, ChangeSet, ColorStop, ContentOp, Curve, Draw, Extend, FontId, Glyph, GlyphRun,
    GlyphStyle, Group, ImageId, ImagePattern, Instant, Interpolation, LayerId, LayerOp,
    LinearGradient, MeshColorInterpolation, MeshGradient, Op as TreeOp, Paint, Picture, Prop,
    RadialGradient, Retarget, Sampling, ShaderId, ShaderPaint, Shadow, ShapeData, StaticRecorder,
    SweepGradient,
};

use super::buffer::{CommandBuffer, Field};
use super::encoder::{Encoder, HostEntry, PlatformViewBinding};
use super::fonts::FontInfo;
use super::lower::{Caches, Lower, Pools, Scratch};
use super::protocol::{MESH_BAND_PATCHES, NONE, Op, effect_kind};

use super::resources::{Kind, SharedRegistry};
use super::{HwuiError, HwuiSurface, HwuiTarget};
use cherenkov_record::TextLayoutId;
use cherenkov_record::{Animatable, Fixed, Live, Shared, SurfaceId};
use std::cell::Cell;

use super::text::{
    ShapeRequest, TextAlignment, TextLayoutIds, TextRun, Utf16Index, describe_paragraph,
    describe_run,
};

/// One encoded scene: its frames' words and its event log.
struct Scene {
    name: &'static str,
    frames: Vec<Vec<u32>>,
    log: Vec<String>,
}

const fn color(r: f32, g: f32, b: f32, a: f32) -> WorkingColor {
    WorkingColor {
        components: [r, g, b, a],
    }
}

const fn prop<T: Animatable>(target: T) -> Prop<T> {
    Prop {
        target,
        animation: None,
        start: None,
    }
}

/// Clips `id` to `target` at once.
const fn clip(id: LayerId, target: ShapeData) -> LayerOp {
    LayerOp::Clip(
        id,
        Some(Retarget {
            target,
            animation: None,
            start: None,
        }),
    )
}

fn stops() -> Vec<ColorStop> {
    vec![
        ColorStop {
            offset: 0.0,
            color: color(1.0, 0.0, 0.0, 1.0),
        },
        ColorStop {
            offset: 1.0,
            color: color(0.0, 0.0, 1.0, 0.5),
        },
    ]
}

fn changes(ops: Vec<TreeOp<HwuiTarget>>) -> ChangeSet<HwuiTarget> {
    ChangeSet {
        clear: Some(color(1.0, 1.0, 1.0, 1.0)),
        storage_space: None,
        ops,
        recycled: Vec::new(),
        animating: false,
    }
}

fn layer(op: LayerOp) -> TreeOp<HwuiTarget> {
    TreeOp::Layer(op)
}

/// A path of every segment kind.
fn triangle() -> BezPath {
    let mut triangle = BezPath::new();
    triangle.move_to((0.0, 0.0));
    triangle.line_to((30.0, 0.0));
    triangle.quad_to((30.0, 15.0), (15.0, 30.0));
    triangle.curve_to((10.0, 30.0), (5.0, 20.0), (0.0, 0.0));
    triangle.close_path();
    triangle
}

/// Every shape, paint and recording construct the lowering table names.
fn rich_picture(font: u32, bitmap: u32, runtime: u32, text: u32) -> Picture {
    let shared = Picture::record(|r| {
        r.fill(
            Rect::new(0.0, 0.0, 4.0, 4.0),
            Paint::Solid(color(0.0, 1.0, 0.0, 1.0)),
        );
    });
    let triangle = triangle();
    Picture::record(|r| {
        r.fill(
            Rect::new(0.0, 0.0, 40.0, 30.0),
            Paint::Solid(color(1.0, 0.0, 0.0, 1.0)),
        );
        r.text(
            TextLayoutId::new(u64::from(text)),
            Affine::translate((2.0, 3.0)) * Affine::scale(1.5),
        );
        r.painted_text(
            TextLayoutId::new(u64::from(text)),
            Affine::translate((2.0, 15.0)),
            Paint::Solid(color(0.2, 0.4, 0.8, 1.0)),
        );
        r.stroke(
            RoundedRect::new(2.0, 2.0, 38.0, 28.0, 4.0),
            Stroke::new(2.0).with_dashes(1.0, [4.0, 2.0]),
            Paint::Linear(LinearGradient {
                start: Point::new(0.0, 0.0),
                end: Point::new(40.0, 0.0),
                stops: stops(),
                extend: Extend::Repeat,
                interpolation: Interpolation::SrgbEncoded,
            }),
        );
        r.shadow(
            RoundedRect::new(4.0, 4.0, 20.0, 20.0, 3.0),
            Shadow {
                sigma: 3.0,
                offset: Vec2::new(0.0, 2.0),
                spread: 1.0,
                color: color(0.0, 0.0, 0.0, 0.25),
            },
        );
        r.fill(Circle::new((20.0, 15.0), 5.0), radial_paint());
        r.fill(Rect::new(0.0, 0.0, 10.0, 10.0), sweep_paint());
        r.fill(
            Rect::new(0.0, 0.0, 8.0, 8.0),
            Paint::Image(ImagePattern {
                image: ImageId::new(u64::from(bitmap)),
                transform: Affine::scale(2.0),
                extend_x: Extend::Repeat,
                extend_y: Extend::Reflect,
                sampling: Sampling::Nearest,
            }),
        );
        r.fill(
            Rect::new(0.0, 0.0, 6.0, 6.0),
            Paint::Shader(ShaderPaint {
                shader: ShaderId::new(u64::from(runtime)),
                uniforms: vec![0.5, 1.0],
            }),
        );
        r.fill(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Paint::Sweep(SweepGradient {
                center: Point::new(5.0, 5.0),
                start_angle: 1.0,
                end_angle: 1.0 - TAU / 3.0,
                stops: stops(),
                extend: Extend::Reflect,
                interpolation: Interpolation::SrgbEncoded,
            }),
        );
        r.fill(Rect::new(0.0, 0.0, 10.0, 10.0), mesh_paint());
        r.stroke(
            Circle::new((5.0, 5.0), 4.0),
            Stroke::new(2.0),
            Paint::Mesh(mesh(1, 1).interpolation(MeshColorInterpolation::Smoothstep)),
        );
        r.glyphs(glyph_run(font), mesh_paint());
        r.glyphs(glyph_run(font), Paint::Solid(color(0.0, 0.0, 0.0, 1.0)));
        r.glyphs(varied_run(font), Paint::Solid(color(0.0, 0.0, 0.0, 1.0)));
        r.image(
            ImageId::new(u64::from(bitmap)),
            Rect::new(0.0, 0.0, 16.0, 16.0),
            Sampling::Linear,
        );
        r.stroke(
            Line::new((0.0, 0.0), (10.0, 10.0)),
            Stroke::new(1.0),
            Paint::Solid(color(0.0, 0.0, 0.0, 1.0)),
        );
        record_structure(r, &shared, triangle);
    })
}

/// Clips, a transform, a group and a shared picture.
fn record_structure(r: &mut StaticRecorder, shared: &Picture, triangle: BezPath) {
    r.clip(Rect::new(0.0, 0.0, 20.0, 20.0), |r| {
        r.fill(
            Rect::new(0.0, 0.0, 30.0, 30.0),
            Paint::Solid(color(0.5, 0.5, 0.5, 1.0)),
        );
    });
    r.clip(triangle, |r| {
        r.fill(
            Rect::new(0.0, 0.0, 30.0, 30.0),
            Paint::Solid(color(0.2, 0.4, 0.6, 1.0)),
        );
    });
    r.transform(Affine::skew(0.25, 0.0), |r| {
        r.fill(
            Rect::new(0.0, 0.0, 5.0, 5.0),
            Paint::Solid(color(0.1, 0.1, 0.1, 1.0)),
        );
    });
    r.group(Group::new().opacity(0.5), |r| {
        r.fill(
            Rect::new(0.0, 0.0, 5.0, 5.0),
            Paint::Solid(color(1.0, 0.0, 1.0, 1.0)),
        );
        r.fill(
            Rect::new(2.0, 2.0, 7.0, 7.0),
            Paint::Solid(color(0.0, 1.0, 1.0, 1.0)),
        );
    });
    r.picture(shared, Affine::translate((5.0, 5.0)));
}

fn radial_paint() -> Paint {
    Paint::Radial(RadialGradient {
        start_center: Point::new(20.0, 15.0),
        start_radius: 0.0,
        end_center: Point::new(22.0, 15.0),
        end_radius: 5.0,
        stops: stops(),
        extend: Extend::Reflect,
        interpolation: Interpolation::SrgbEncoded,
    })
}

fn sweep_paint() -> Paint {
    Paint::Sweep(SweepGradient {
        center: Point::new(5.0, 5.0),
        start_angle: 0.0,
        end_angle: TAU,
        stops: stops(),
        extend: Extend::Pad,
        interpolation: Interpolation::SrgbEncoded,
    })
}

fn mesh_paint() -> Paint {
    Paint::Mesh(mesh(1, 1))
}

/// A `columns × rows` mesh over a square of side 10 per patch, its
/// corners cycling through four colours.
fn mesh(columns: u32, rows: u32) -> MeshGradient {
    let palette = [
        color(1.0, 0.0, 0.0, 1.0),
        color(0.0, 1.0, 0.0, 1.0),
        color(0.0, 0.0, 1.0, 0.5),
        color(1.0, 1.0, 0.0, 1.0),
    ];
    let (mut points, mut colors) = (Vec::new(), Vec::new());
    for row in 0..=rows {
        for column in 0..=columns {
            points.push(Point::new(f64::from(column) * 10.0, f64::from(row) * 10.0));
            colors.push(palette[((row + column) % 4) as usize]);
        }
    }
    MeshGradient::new(columns, rows, points, colors)
        .expect("the loops push one vertex per grid corner for a non-empty grid")
}

/// A dashed stroke of a variation instance of [`glyph_run`]'s font: a
/// derived font, released with its base.
fn varied_run(font: u32) -> GlyphRun {
    GlyphRun {
        coords: Arc::from([8192]),
        style: GlyphStyle::Stroke(Stroke::new(0.5).with_dashes(0.5, [2.0, 1.0, 0.5])),
        ..glyph_run(font)
    }
}

fn glyph_run(font: u32) -> GlyphRun {
    GlyphRun {
        font: FontId::new(u64::from(font)),
        size: 14.0,
        coords: Arc::from([]),
        glyphs: Arc::from([
            Glyph {
                id: 3,
                x: 1.0,
                y: 12.0,
                transform: None,
            },
            Glyph {
                id: 9,
                x: 8.5,
                y: 12.0,
                transform: None,
            },
        ]),
        style: GlyphStyle::Fill,
    }
}

fn plain_picture() -> Picture {
    Picture::record(|r| {
        r.fill(
            Rect::new(0.0, 0.0, 12.0, 12.0),
            Paint::Solid(color(0.0, 0.5, 0.0, 1.0)),
        );
    })
}

/// A tree of three layers — one scrolled, one skewed — over two frames: the
/// first creates and records everything, the second removes a layer,
/// replaces content and releases every registered resource kind.
#[expect(
    clippy::too_many_lines,
    reason = "a scene fixture reads as one staged sequence; splitting it would scatter the script it exists to spell out"
)]
fn tree_scene() -> Result<Scene, HwuiError> {
    let mut encoder = Encoder::new()?;
    let mut registry = encoder.registry().lock();
    let font = registry.acquire(Kind::Font)?;
    registry.set_font_info(
        font,
        FontInfo::synthetic(
            [-0.25, -0.3, 1.2, 1.1],
            &[(u32::from_be_bytes(*b"wght"), 100.0, 400.0, 900.0)],
        ),
    );
    let bitmap = registry.acquire(Kind::Bitmap)?;
    let runtime = registry.acquire(Kind::RuntimeShader)?;
    let effect = registry.acquire(Kind::Effect)?;
    drop(registry);
    let text_layout = encoder.text_layouts().acquire()?;
    encoder
        .text_layouts()
        .register(text_layout, Rect::new(0.0, 0.0, 20.0, 10.0));
    let root = encoder.tree().root();
    let (card, scroller, skewed, portal) = (
        LayerId::new(101),
        LayerId::new(102),
        LayerId::new(103),
        LayerId::new(104),
    );
    let mut frames = Vec::new();

    encoder.commit(changes(vec![
        layer(LayerOp::Create(card)),
        layer(LayerOp::Push {
            parent: root,
            child: card,
        }),
        layer(LayerOp::Content(
            card,
            Some(ContentOp::Replace(rich_picture(
                font,
                bitmap,
                runtime,
                text_layout,
            ))),
        )),
        layer(LayerOp::Translation(card, prop(Vec2::new(10.5, 20.0)))),
        layer(LayerOp::Opacity(card, prop(0.5))),
        layer(clip(
            card,
            ShapeData::RoundedRect(RoundedRect::new(0.0, 0.0, 40.0, 30.0, 6.0)),
        )),
        layer(LayerOp::Blend(card, BlendMode::Multiply)),
        layer(LayerOp::Create(scroller)),
        layer(LayerOp::Push {
            parent: root,
            child: scroller,
        }),
        layer(LayerOp::Content(
            scroller,
            Some(ContentOp::Replace(plain_picture())),
        )),
        layer(LayerOp::ScrollOffset(scroller, prop(Vec2::new(0.0, 30.0)))),
        layer(LayerOp::Rotation(scroller, prop(0.3))),
        layer(LayerOp::Create(skewed)),
        layer(LayerOp::Push {
            parent: scroller,
            child: skewed,
        }),
        layer(LayerOp::Content(
            skewed,
            Some(ContentOp::Replace(plain_picture())),
        )),
        layer(LayerOp::Skew(skewed, prop(Vec2::new(0.3, 0.0)))),
        layer(LayerOp::Create(portal)),
        layer(LayerOp::Push {
            parent: scroller,
            child: portal,
        }),
    ]))?;
    encoder.set_platform_views(&[PlatformViewBinding::new(
        portal,
        7,
        Rect::new(0.0, 0.0, 20.0, 10.0),
    )]);
    encoder.set_host_order(&[HostEntry::Layer(root)]);
    frames.push(encoder.frame(Instant::now(), 1.0)?.words().to_vec());

    encoder.set_platform_views(&[]);
    encoder.commit(changes(vec![
        layer(LayerOp::Detach {
            parent: scroller,
            child: portal,
        }),
        layer(LayerOp::Remove(portal)),
        layer(LayerOp::Detach {
            parent: scroller,
            child: skewed,
        }),
        layer(LayerOp::Remove(skewed)),
        layer(LayerOp::Content(
            card,
            Some(ContentOp::Replace(plain_picture())),
        )),
    ]))?;
    let mut registry = encoder.registry().lock();
    registry.release(Kind::Font, font);
    registry.release(Kind::Bitmap, bitmap);
    registry.release(Kind::RuntimeShader, runtime);
    registry.release(Kind::Effect, effect);
    drop(registry);
    encoder.text_layouts().release(text_layout);
    encoder.set_host_order(&[HostEntry::Layer(root)]);
    frames.push(encoder.frame(Instant::now(), 1.0)?.words().to_vec());

    Ok(Scene {
        name: "tree",
        frames,
        log: encoder.take_log(),
    })
}

/// The op no tree scene reaches directly: a node's effect definition and
/// binding.
fn direct_scene() -> Result<Scene, HwuiError> {
    // A defined effect a node then draws through: one blur stage and one
    // colour stage, emitted straight into the record's payload.
    let stages = vec![
        Field::U("kind", effect_kind::BLUR),
        Field::F("v0", 8.0),
        Field::F("v1", 0.0),
        Field::F("v2", 0.0),
        Field::F("v3", 0.0),
        Field::F("v4", 0.0),
        Field::F("v5", 0.0),
        Field::F("v6", 0.0),
        Field::F("v7", 0.0),
        Field::F("v8", 0.0),
        Field::F("v9", 0.0),
        Field::F("v10", 0.0),
        Field::F("v11", 0.0),
        Field::U("kind", effect_kind::LINEAR_COLOR),
        Field::F("v0", 1.0),
        Field::F("v1", 0.0),
        Field::F("v2", 0.0),
        Field::F("v3", 0.0),
        Field::F("v4", 0.0),
        Field::F("v5", 1.0),
        Field::F("v6", 0.0),
        Field::F("v7", 0.0),
        Field::F("v8", 0.0),
        Field::F("v9", 0.0),
        Field::F("v10", 1.0),
        Field::F("v11", 0.0),
        Field::U("kind", effect_kind::LUMA_CURVE),
        Field::F("v0", 0.9),
        Field::F("v1", 0.83),
        Field::F("v2", 0.925),
        Field::F("v3", 0.815),
        Field::F("v4", 0.75),
        Field::F("v5", 0.375),
        Field::F("v6", 0.1),
        Field::F("v7", 0.0),
        Field::F("v8", 0.0),
        Field::F("v9", 0.0),
        Field::F("v10", 0.0),
        Field::F("v11", 0.0),
    ];
    let _ = &stages; // kept: the extend below reads it
    let mut buffer = CommandBuffer::new();
    let mut pools = Pools::new();
    let mut caches = Caches::default();
    let registry = SharedRegistry::new();
    let mut scratch = Scratch::default();
    let text_layouts = TextLayoutIds::new();
    buffer.begin_frame();
    let mut lower = Lower {
        buffer: &mut buffer,
        pools: &mut pools,
        caches: &mut caches,
        registry: &registry,
        text_layouts: &text_layouts,
        scratch: &mut scratch,
        layer: 0,
        density: 1.0,
    };
    let mut define = vec![Field::U("effect", 0), Field::U("stages", 3)];
    define.extend_from_slice(&stages);
    lower.buffer.op(Op::DefineEffect, &define)?;
    let node = lower.create_node()?;
    lower.buffer.op(
        Op::SetEffect,
        &[Field::U("node", node), Field::U("effect", 0)],
    )?;
    lower.buffer.op(
        Op::SetEffect,
        &[Field::U("node", node), Field::U("effect", NONE)],
    )?;
    lower.open_at(node, [0, 0], [16, 16])?;
    lower.close()?;
    let words = buffer.finish()?.to_vec();
    Ok(Scene {
        name: "direct",
        frames: vec![words],
        log: buffer.take_log(),
    })
}

fn write(dir: &Path, scene: &Scene) {
    for (index, words) in scene.frames.iter().enumerate() {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        std::fs::write(dir.join(format!("{}-{index}.bin", scene.name)), bytes)
            .expect("the contract directory is writable");
    }
    let mut log = scene.log.join("\n");
    log.push('\n');
    std::fs::write(dir.join(format!("{}.log", scene.name)), log)
        .expect("the contract directory is writable");
}

#[test]
fn a_filtered_layer_defines_binds_and_updates_without_remount() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters;

    let mut surface = HwuiSurface::new(SurfaceId::new(9), || {}).expect("an empty root encodes");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let child = Shared::layer(&shared);
    let brightness = nami::binding(0.5f32);
    let mut guards = waterui_graphics::backend::ParamGuards::default();
    let wakes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wake_counter = std::sync::Arc::clone(&wakes);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(filters::Brightness(guards.bind(brightness.clone()))),
            std::sync::Arc::new(move || {
                wake_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        )
        .expect("a brightness chain registers on API 34");
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&child);
        tx[&child]
            .layout_size(kurbo::Size::new(10.0, 10.0))
            .filter(registration.filter_id())
            .record(|c| {
                c.fill(
                    kurbo::Rect::new(0.0, 0.0, 10.0, 10.0),
                    color(1.0, 0.0, 0.0, 1.0),
                );
            });
    });
    let mut time = Instant::now();
    let _ = surface
        .frame(time, 1.0)
        .expect("the filtered frame encodes");
    let log = surface.take_log();
    let define = log.iter().position(|l| l.starts_with("DefineEffect"));
    let set = log.iter().position(|l| l.starts_with("SetEffect"));
    let record = log.iter().position(|l| l.starts_with("Record"));
    assert!(define.is_some() && set.is_some(), "{log:?}");
    assert!(define < set, "the definition precedes the binding: {log:?}");
    assert!(record.is_some(), "the leaf records its content: {log:?}");

    // An unchanged frame re-emits nothing.
    time += std::time::Duration::from_millis(16);
    let _ = surface.frame(time, 1.0).expect("the idle frame encodes");
    let log = surface.take_log();
    for op in ["DefineEffect", "SetEffect", "CreateNode", "Record"] {
        assert!(!log.iter().any(|l| l.starts_with(op)), "{op}: {log:?}");
    }

    brightness.set(0.75);
    assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 1);
    time += std::time::Duration::from_millis(16);
    let _ = surface
        .frame(time, 1.0)
        .expect("the parameter update encodes");
    let log = surface.take_log();
    assert_eq!(
        log.iter()
            .filter(|line| line.starts_with("DefineEffect"))
            .count(),
        1,
        "{log:?}"
    );
    for op in ["SetEffect", "CreateNode", "Record"] {
        assert!(
            !log.iter().any(|line| line.starts_with(op)),
            "{op}: {log:?}"
        );
    }

    // Clearing the filter binds NONE and re-emits the implicit clip.
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&child].clear_filter();
    });
    time += std::time::Duration::from_millis(16);
    let _ = surface.frame(time, 1.0).expect("the cleared frame encodes");
    let log = surface.take_log();
    let none = log
        .iter()
        .find(|l| l.starts_with("SetEffect") && l.contains("effect=4294967295"));
    assert!(none.is_some(), "{log:?}");
    let position = log
        .iter()
        .find(|l| l.starts_with("SetPosition") && l.ends_with("clip=1"));
    assert!(position.is_some(), "the implicit clip returns: {log:?}");

    // Detaching releases the registration's effect after the layer stops
    // naming it.
    drop(registration);
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].remove(&child);
    });
    time += std::time::Duration::from_millis(16);
    let _ = surface.frame(time, 1.0).expect("the detach frame encodes");
    let log = surface.take_log();
    assert!(
        log.iter().any(|l| l.starts_with("ReleaseEffect")),
        "{log:?}"
    );
}

/// The stretch's frame is given in device pixels; the node it draws is
/// found through its ancestors' scale and its own extent origin, so the
/// definition the platform runs carries the frame in the node's space.
#[test]
fn a_stretched_layer_defines_its_frame_in_the_nodes_space() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters::OverscrollStretch;

    let mut surface = HwuiSurface::new(SurfaceId::new(11), || {}).expect("an empty root encodes");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let parent = Shared::layer(&shared);
    let child = Shared::layer(&shared);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(OverscrollStretch {
                frame: [2.0f32, 0.0, 0.0, 2.0, 50.0, 70.0],
                size: [50.0, 60.0],
                stretch: [0.0, 0.1],
            }),
            std::sync::Arc::new(|| {}),
        )
        .expect("the stretch registers");
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&parent);
        tx[&parent].transform(kurbo::Affine::translate((5.0, 7.0)) * kurbo::Affine::scale(2.0));
        tx[&parent].push(&child);
        tx[&child]
            .layout_size(kurbo::Size::new(50.0, 60.0))
            .filter(registration.filter_id())
            .record(|c| {
                c.fill(
                    kurbo::Rect::new(10.0, 20.0, 60.0, 80.0),
                    color(1.0, 0.0, 0.0, 1.0),
                );
            });
    });
    let _ = surface
        .frame(Instant::now(), 2.0)
        .expect("the stretched frame encodes");
    let log = surface.take_log();
    // The child's extent starts at (10, 20), and the node spans the
    // density's two pixels per unit, so its pixel `p` lands at device
    // (5, 7) + 2·(10, 20) + p = (25, 47) + p. The frame puts the viewport
    // position `u` at (50, 70) + 2u, which is the node's pixel
    // (25, 23) + 2u: the platform filters the node in device pixels, so
    // the frame keeps the density and nothing else.
    assert_frame(defined_frame(&log), [2.0, 0.0, 0.0, 2.0, 25.0, 23.0]);
}

/// The value of float field `name` of the first line starting with `op`.
fn float_field(log: &[String], op: &str, name: &str) -> f32 {
    let line = log
        .iter()
        .find(|line| line.starts_with(op))
        .unwrap_or_else(|| panic!("no {op}: {log:?}"));
    let field = format!(" {name}=");
    let at = line.find(&field).unwrap_or_else(|| panic!("{line}")) + field.len();
    f32::from_bits(u32::from_str_radix(&line[at..at + 8], 16).expect("hex bits"))
}

/// The value of integer field `name` of the first line starting with `op`.
fn int_field(log: &[String], op: &str, name: &str) -> i32 {
    let line = log
        .iter()
        .find(|line| line.starts_with(op))
        .unwrap_or_else(|| panic!("no {op}: {log:?}"));
    let field = format!(" {name}=");
    let at = line.find(&field).unwrap_or_else(|| panic!("{line}")) + field.len();
    line[at..]
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("{line}"))
}

/// A node that carries an effect is rasterized by the platform into a layer
/// of the node's own width by height, so under a density-scaled ancestor it
/// spans the density's pixels per point and scales by the inverse, which
/// leaves where it lands unchanged; a node without an effect stays in
/// points under the ancestor's scale.
#[test]
fn an_effect_node_spans_device_pixels_under_the_density() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters;

    const DENSITY: f64 = 2.625;
    let mut surface = HwuiSurface::new(SurfaceId::new(17), || {}).expect("an empty root");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let window = Shared::layer(&shared);
    let filtered = Shared::layer(&shared);
    let plain = Shared::layer(&shared);
    let mut guards = waterui_graphics::backend::ParamGuards::default();
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(filters::Brightness(
                guards.bind(nami::binding::<f32>(0.5_f32)),
            )),
            std::sync::Arc::new(|| {}),
        )
        .expect("a brightness chain registers on API 34");
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&window);
        tx[&window].transform(Affine::scale(DENSITY));
        tx[&window].push(&filtered);
        tx[&window].push(&plain);
        for layer in [&filtered, &plain] {
            tx[layer]
                .layout_size(kurbo::Size::new(40.0, 24.0))
                .record(|c| {
                    c.fill(
                        kurbo::Rect::new(0.0, 0.0, 40.0, 24.0),
                        color(1.0, 0.0, 0.0, 1.0),
                    );
                });
        }
        tx[&filtered].filter(registration.filter_id());
    });
    let _ = surface
        .frame(Instant::now(), DENSITY)
        .expect("the frame encodes");
    let log = surface.take_log();

    let node_of = |layer: &cherenkov_record::Layer| {
        surface.encoder().node(layer.id()).expect("a mounted node")
    };
    let (filtered, plain) = (node_of(&filtered), node_of(&plain));
    let line = |op: &str, node: u32| format!("{op} node={node} ");

    // 40 × 24 points at 2.625 pixels per point.
    let position = line("SetPosition", filtered);
    assert_eq!(int_field(&log, &position, "right"), 105, "{log:?}");
    assert_eq!(int_field(&log, &position, "bottom"), 63, "{log:?}");
    let record = line("Record", filtered);
    assert_eq!(int_field(&log, &record, "width"), 105, "{log:?}");
    assert_eq!(int_field(&log, &record, "height"), 63, "{log:?}");
    let transform = line("SetTransform", filtered);
    #[expect(clippy::cast_possible_truncation, reason = "the wire carries f32")]
    let inverse = (1.0 / DENSITY) as f32;
    assert_eq!(float_field(&log, &transform, "scale_x"), inverse);
    assert_eq!(float_field(&log, &transform, "scale_y"), inverse);

    let position = line("SetPosition", plain);
    assert_eq!(int_field(&log, &position, "right"), 40, "{log:?}");
    assert_eq!(int_field(&log, &position, "bottom"), 24, "{log:?}");
    assert_eq!(
        int_field(&log, &line("Record", plain), "width"),
        40,
        "{log:?}"
    );
}

/// A stretched scroll-like layer under a transformed ancestor: `parent`
/// under the root with the transform `edit` writes, and a 50 × 60 `child`
/// whose extent starts at (10, 20), drawn with a stretch whose frame is
/// `[2, 0, 0, 2, 50, 70]` in device pixels.
struct StretchScene {
    surface: HwuiSurface,
    parent: cherenkov_record::Layer,
    child: cherenkov_record::Layer,
    registration: super::effects::EffectRegistration,
    time: Instant,
}

impl StretchScene {
    fn new(id: u64, edit: impl FnOnce(&mut cherenkov_record::LayerEdit<HwuiTarget>)) -> Self {
        use crate::renderer::mount::target::FilterRegistration;
        use waterui_graphics::backend::AnyEffect;
        use waterui_graphics::backend::filtrate::filters::OverscrollStretch;

        let surface = HwuiSurface::new(SurfaceId::new(id), || {}).expect("an empty root");
        let shared = surface.shared().clone();
        let root = Shared::root(&shared);
        let parent = Shared::layer(&shared);
        let child = Shared::layer(&shared);
        let registration = surface
            .encoder()
            .effects()
            .register(
                AnyEffect::filter(OverscrollStretch {
                    frame: [2.0f32, 0.0, 0.0, 2.0, 50.0, 70.0],
                    size: [50.0, 60.0],
                    stretch: [0.0, 0.1],
                }),
                std::sync::Arc::new(|| {}),
            )
            .expect("the stretch registers");
        Shared::run_transaction(&shared, None, None, |tx| {
            tx[&root].push(&parent);
            edit(&mut tx[&parent]);
            tx[&parent].push(&child);
            tx[&child]
                .layout_size(kurbo::Size::new(50.0, 60.0))
                .filter(registration.filter_id())
                .record(|c| {
                    c.fill(
                        kurbo::Rect::new(10.0, 20.0, 60.0, 80.0),
                        color(1.0, 0.0, 0.0, 1.0),
                    );
                });
        });
        Self {
            surface,
            parent,
            child,
            registration,
            time: Instant::now(),
        }
    }

    /// Encodes one more frame, 16 ms on, and returns its log and whether
    /// it asks for another.
    fn frame(&mut self) -> Result<(Vec<String>, bool), HwuiError> {
        self.time += Duration::from_millis(16);
        let animating = {
            let frame = self.surface.frame(self.time, 1.0)?;
            frame.content_animating() || frame.sampling().rate.is_some()
        };
        Ok((self.surface.take_log(), animating))
    }

    fn transaction(
        &self,
        edit: impl FnOnce(&mut cherenkov_record::Transaction<'_, HwuiTarget>, &Self),
    ) {
        Shared::run_transaction(self.surface.shared(), None, None, |tx| edit(tx, self));
    }
}

/// The frame of the last `DefineEffect` in `log`: `v0`–`v5`.
fn defined_frame(log: &[String]) -> [f32; 6] {
    let define = log
        .iter()
        .rfind(|line| line.starts_with("DefineEffect"))
        .unwrap_or_else(|| panic!("{log:?}"));
    std::array::from_fn(|index| {
        let field = format!(" v{index}=");
        let at = define.find(&field).unwrap_or_else(|| panic!("{define}")) + field.len();
        f32::from_bits(u32::from_str_radix(&define[at..at + 8], 16).expect("hex bits"))
    })
}

fn assert_frame(actual: [f32; 6], expected: [f32; 6]) {
    for (actual, expected) in actual.iter().zip(expected) {
        assert!(
            (actual - expected).abs() < 1e-3,
            "{actual:?} against {expected:?}"
        );
    }
}

/// A quarter turn under a doubling: the platform draws the filtered node
/// through the whole turn and scale, so the frame turns into the node's
/// pixels and loses the scale. By hand: the node's pixel `(x, y)` lands at
/// `(-2y - 40, 2x + 20)`, and the viewport position `u` the frame puts at
/// device `(2u.x + 50, 2u.y + 70)` is the node's pixel
/// `(u.y + 25, -u.x - 45)`.
#[test]
fn a_stretched_layer_under_a_rotated_ancestor_defines_its_frame_in_the_nodes_pixels() {
    let mut scene = StretchScene::new(12, |parent| {
        parent.transform(Affine::rotate(std::f64::consts::FRAC_PI_2) * Affine::scale(2.0));
    });
    let (log, _) = scene.frame().expect("the rotated stretch encodes");
    assert_frame(defined_frame(&log), [0.0, -1.0, 1.0, 0.0, 25.0, -45.0]);
}

/// A skewed ancestor (a `Concat` placement) leaves the node's pixels
/// sheared against device pixels; the frame is carried back through the
/// whole shear.
#[test]
fn a_stretched_layer_under_a_skewed_ancestor_defines_its_frame_in_the_nodes_pixels() {
    let skew = Affine::new([1.0, 0.0, 0.5, 1.0, 3.0, 4.0]);
    let mut scene = StretchScene::new(13, |parent| {
        parent.transform(skew);
    });
    let (log, _) = scene.frame().expect("the skewed stretch encodes");
    let node = skew * Affine::translate((10.0, 20.0));
    let expected = node.inverse() * Affine::new([2.0, 0.0, 0.0, 2.0, 50.0, 70.0]);
    let frame = defined_frame(&log);
    assert_frame(frame, expected.as_coeffs().map(super::geometry::narrow));
    // The shear is real: the frame is not an axis-aligned scale.
    assert!(frame[1].abs() > 1e-3 || frame[2].abs() > 1e-3, "{frame:?}");
}

/// The log of one frame of a scroll container's inner layer under a window
/// density and a rotated, non-uniformly scaled ancestor, set up as the
/// scroll mount sets it up: the layer clips to `viewport`, scrolls its
/// content, and draws the stretch whose frame carries the viewport's own
/// space to device pixels.
fn stretched_scroll_log(viewport: kurbo::Rect) -> Vec<String> {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters::OverscrollStretch;

    let density = Affine::scale(2.625);
    let placement = Affine::translate((16.0, 412.0))
        * Affine::rotate(10f64.to_radians())
        * Affine::scale_non_uniform(0.9, 0.7);
    let frame = (density * placement * Affine::translate(viewport.origin().to_vec2()))
        .as_coeffs()
        .map(super::geometry::narrow);

    let mut surface = HwuiSurface::new(SurfaceId::new(16), || {}).expect("an empty root");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let window = Shared::layer(&shared);
    let scroll = Shared::layer(&shared);
    let inner = Shared::layer(&shared);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(OverscrollStretch {
                frame,
                size: [viewport.width(), viewport.height()].map(super::geometry::narrow),
                stretch: [0.0, 0.04],
            }),
            std::sync::Arc::new(|| {}),
        )
        .expect("the stretch registers");
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&window);
        tx[&window].transform(density);
        tx[&window].push(&scroll);
        tx[&scroll].transform(placement);
        tx[&scroll].push(&inner);
        tx[&inner]
            .layout_size(kurbo::Size::new(350.0, 828.0))
            .clip(viewport)
            .scroll_offset(Vec2::new(0.0, 30.0))
            .filter(registration.filter_id())
            .record(|c| {
                for row in 0..12u8 {
                    let top = f64::mul_add(f64::from(row), 64.0, 60.0);
                    c.fill(
                        kurbo::Rect::new(0.0, top, 350.0, top + 64.0),
                        color(f32::from(row) / 12.0, 0.5, 0.0, 1.0),
                    );
                }
            });
    });
    let _ = surface
        .frame(Instant::now(), 2.625)
        .expect("the stretched scroll encodes");
    drop(registration);
    surface.take_log()
}

/// The scroll layer of [`stretched_scroll_log`] clips to its viewport as a
/// property of the node that draws the effect, so the platform clips the
/// filtered result; the frame must then span exactly that clip in the
/// node's pixels, or the warp's pinned far edge lies past the clip and the
/// pull drags content from inside the clip across it.
#[test]
fn a_stretched_scroll_layer_frames_exactly_its_clip_under_a_scaled_rotated_ancestor() {
    // A viewport off the layer's origin, over content with a top inset, so
    // the node's extent starts neither at the layer's origin nor at the
    // viewport's. A node clip is whole node pixels, so the viewport's edges
    // relative to the node's origin, (8, 30), are multiples of eight
    // points: whole pixels at 2.625 pixels per point.
    let viewport = kurbo::Rect::new(8.0, 14.0, 344.0, 238.0);
    let log = stretched_scroll_log(viewport);

    let node_of = |op: &str| {
        log.iter()
            .rfind(|line| line.starts_with(op))
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("node="))
            })
            .unwrap_or_else(|| panic!("no {op}: {log:?}"))
    };
    assert_eq!(
        node_of("SetEffect "),
        node_of("SetClip "),
        "the clip and the effect share a node: {log:?}"
    );
    let set_clip = log
        .iter()
        .rfind(|line| line.starts_with("SetClip "))
        .expect("checked above");
    let field = |name: &str| -> f64 {
        set_clip
            .split_whitespace()
            .find_map(|field| field.strip_prefix(&format!("{name}=")))
            .and_then(|value| value.parse::<i32>().ok())
            .map_or_else(|| panic!("{name}: {set_clip}"), f64::from)
    };
    let clip = kurbo::Rect::new(field("left"), field("top"), field("right"), field("bottom"));

    let defined = defined_frame(&log).map(f64::from);
    let framed = Affine::new(defined).transform_rect_bbox(kurbo::Rect::from_origin_size(
        kurbo::Point::ORIGIN,
        viewport.size(),
    ));
    for (edge, (framed, clip)) in [
        ("left", (framed.x0, clip.x0)),
        ("top", (framed.y0, clip.y0)),
        ("right", (framed.x1, clip.x1)),
        ("bottom", (framed.y1, clip.y1)),
    ] {
        assert!(
            (framed - clip).abs() < 1e-3,
            "the frame's {edge} edge {framed} is not the clip's {clip}: {defined:?} {set_clip}"
        );
    }
    // The node's pixels are where the platform filters it, device pixels:
    // the frame keeps the density, not the ancestor's rotation and scale.
    for (actual, expected) in defined[..4].iter().zip([2.625, 0.0, 0.0, 2.625]) {
        assert!((actual - expected).abs() < 1e-5, "{defined:?}");
    }
}

/// A scroll layer running its overscroll stretch in [`FilterSpace::Local`]
/// passes only the viewport's local origin and extent; HWUI frames the clip
/// identically under a rotated, scaled ancestor and does not redefine the
/// effect when the ancestor's transform moves (#2934).
#[test]
fn a_local_stretched_scroll_layer_frames_its_clip_without_redefining_on_ancestor_motion() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters::OverscrollStretch;

    let viewport = kurbo::Rect::new(8.0, 14.0, 344.0, 238.0);
    let density = 2.625_f64;
    let placement = Affine::translate((16.0, 412.0))
        * Affine::rotate(10f64.to_radians())
        * Affine::scale_non_uniform(0.9, 0.7);
    let local_frame = Affine::translate(viewport.origin().to_vec2())
        .as_coeffs()
        .map(super::geometry::narrow);

    let mut surface = HwuiSurface::new(SurfaceId::new(17), || {}).expect("an empty root");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let window = Shared::layer(&shared);
    let scroll = Shared::layer(&shared);
    let inner = Shared::layer(&shared);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(OverscrollStretch {
                frame: local_frame,
                size: [viewport.width(), viewport.height()].map(super::geometry::narrow),
                stretch: [0.0, 0.04],
            }),
            std::sync::Arc::new(|| {}),
        )
        .expect("the local stretch registers");
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&window);
        tx[&window].transform(Affine::scale(density));
        tx[&window].push(&scroll);
        tx[&scroll].transform(placement);
        tx[&scroll].push(&inner);
        tx[&inner]
            .layout_size(kurbo::Size::new(350.0, 828.0))
            .clip(viewport)
            .scroll_offset(Vec2::new(0.0, 30.0))
            .filter(registration.filter_id())
            .filter_space(cherenkov_record::FilterSpace::Local)
            .record(|c| {
                for row in 0..12u8 {
                    let top = f64::mul_add(f64::from(row), 64.0, 60.0);
                    c.fill(
                        kurbo::Rect::new(0.0, top, 350.0, top + 64.0),
                        color(f32::from(row) / 12.0, 0.5, 0.0, 1.0),
                    );
                }
            });
    });
    let _ = surface
        .frame(Instant::now(), density)
        .expect("the local stretched scroll encodes");
    let first_log = surface.take_log();
    let local_defined = defined_frame(&first_log);
    let device_defined = defined_frame(&stretched_scroll_log(viewport));
    assert_frame(local_defined, device_defined);

    // Moving the ancestor must not redefine the local-space effect.
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&scroll].transform(
            Affine::translate((48.0, 380.0))
                * Affine::rotate(22f64.to_radians())
                * Affine::scale_non_uniform(1.1, 0.8),
        );
    });
    let _ = surface
        .frame(Instant::now(), density)
        .expect("the moved ancestor encodes");
    let moved_log = surface.take_log();
    assert!(
        !moved_log
            .iter()
            .any(|line| line.starts_with("DefineEffect")),
        "ancestor motion must not redefine a FilterSpace::Local stretch: {moved_log:?}"
    );
    drop(registration);
}

/// A perspective cannot be carried into the filter's affine frame.
#[test]
fn a_stretched_layer_under_a_projective_ancestor_is_unsupported() {
    let mut scene = StretchScene::new(14, |parent| {
        parent
            .projection(
                cherenkov_record::Projective::perspective(800.0).expect("the distance is valid"),
            )
            .tilt(Vec2::new(0.3, 0.0));
    });
    let error = scene.frame().expect_err("a projective pose has no frame");
    assert!(matches!(error, HwuiError::Unsupported { .. }), "{error:?}");
}

/// A pull follows its ancestor: moving the transform redefines the effect
/// alone; the effect clears at rest, and a rested layer encodes nothing and
/// asks for no further frame.
#[test]
fn a_stretch_follows_its_ancestor_and_clears_at_rest_without_idle_frames() {
    let mut scene = StretchScene::new(15, |parent| {
        parent.transform(Affine::translate((5.0, 7.0)));
    });
    scene.frame().expect("the first frame encodes");

    let (log, animating) = scene.frame().expect("the idle frame encodes");
    for op in ["DefineEffect", "SetEffect", "CreateNode", "Record"] {
        assert!(!log.iter().any(|line| line.starts_with(op)), "{log:?}");
    }
    assert!(!animating, "a held stretch asks for no frame");

    // The ancestor moves by (20, 30): the frame's offset follows it.
    scene.transaction(|tx, scene| {
        tx[&scene.parent].transform(Affine::translate((25.0, 37.0)));
    });
    let (log, animating) = scene.frame().expect("the moved frame encodes");
    assert_frame(defined_frame(&log), [2.0, 0.0, 0.0, 2.0, 15.0, 13.0]);
    for op in ["SetEffect", "CreateNode", "Record"] {
        assert!(!log.iter().any(|line| line.starts_with(op)), "{log:?}");
    }
    assert!(!animating, "following a transform asks for no frame");

    // Rest: the layer binds no effect, and later frames encode nothing.
    scene.transaction(|tx, scene| {
        tx[&scene.child].clear_filter();
    });
    let (log, _) = scene.frame().expect("the rested frame encodes");
    assert!(
        log.iter()
            .any(|line| line.starts_with("SetEffect") && line.contains("effect=4294967295")),
        "{log:?}"
    );
    let (log, animating) = scene.frame().expect("the idle frame after rest encodes");
    assert!(
        !log.iter().any(|line| line.starts_with("DefineEffect")
            || line.starts_with("SetEffect")
            || line.starts_with("CreateNode")),
        "{log:?}"
    );
    assert!(!animating, "a rested layer asks for no frame");
    drop(scene.registration);
}

#[test]
fn a_filtered_recording_group_keeps_its_effect_node() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters;

    let mut surface = HwuiSurface::new(SurfaceId::new(10), || {}).unwrap();
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let child = Shared::layer(&shared);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(filters::Blur(2.0f32)),
            std::sync::Arc::new(|| {}),
        )
        .unwrap();
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&child);
        tx[&child]
            .layout_size(kurbo::Size::new(10.0, 10.0))
            .record(|context| {
                context.group(Group::new().filter(registration.filter_id()), |context| {
                    context.fill(
                        kurbo::Rect::new(0.0, 0.0, 10.0, 10.0),
                        color(1.0, 0.0, 0.0, 1.0),
                    );
                });
            });
    });
    let time = Instant::now();
    let _ = surface.frame(time, 1.0).unwrap();
    let log = surface.take_log();
    let binding = log
        .iter()
        .find(|line| line.starts_with("SetEffect "))
        .unwrap();
    let node = binding
        .split_whitespace()
        .find_map(|field| field.strip_prefix("node="))
        .unwrap();
    assert!(
        log.iter().any(
            |line| line.starts_with(&format!("SetPosition node={node} "))
                && line.ends_with("clip=0")
        ),
        "the filtered group has an unclipped effect node: {log:?}"
    );
    let _ = surface
        .frame(time + std::time::Duration::from_millis(16), 1.0)
        .unwrap();
    let log = surface.take_log();
    for op in ["DefineEffect", "SetEffect", "CreateNode", "Record"] {
        assert!(
            !log.iter().any(|line| line.starts_with(op)),
            "{op}: {log:?}"
        );
    }
}

/// A filtered group's node is an effect node like a layer's: it spans the
/// density's pixels per point, and a density change records it again.
#[test]
fn a_filtered_recording_group_spans_device_pixels_and_follows_the_density() {
    use crate::renderer::mount::target::FilterRegistration;
    use waterui_graphics::backend::AnyEffect;
    use waterui_graphics::backend::filtrate::filters;

    let mut surface = HwuiSurface::new(SurfaceId::new(18), || {}).unwrap();
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let child = Shared::layer(&shared);
    let registration = surface
        .encoder()
        .effects()
        .register(
            AnyEffect::filter(filters::Blur(2.0f32)),
            std::sync::Arc::new(|| {}),
        )
        .unwrap();
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&child);
        tx[&child]
            .layout_size(kurbo::Size::new(10.0, 10.0))
            .record(|context| {
                context.group(Group::new().filter(registration.filter_id()), |context| {
                    context.fill(
                        kurbo::Rect::new(0.0, 0.0, 10.0, 10.0),
                        color(1.0, 0.0, 0.0, 1.0),
                    );
                });
            });
    });
    let time = Instant::now();
    let _ = surface.frame(time, 2.0).unwrap();
    let log = surface.take_log();
    let effect = log
        .iter()
        .find(|line| line.starts_with("SetEffect "))
        .unwrap();
    let node = effect
        .split_whitespace()
        .find_map(|field| field.strip_prefix("node="))
        .unwrap();
    let record = format!("Record node={node} ");
    assert_eq!(int_field(&log, &record, "width"), 20, "{log:?}");
    assert_eq!(int_field(&log, &record, "height"), 20, "{log:?}");
    let transform = format!("SetTransform node={node} ");
    assert_eq!(float_field(&log, &transform, "scale_x"), 0.5, "{log:?}");

    let _ = surface
        .frame(time + std::time::Duration::from_millis(16), 4.0)
        .unwrap();
    let log = surface.take_log();
    let record = log
        .iter()
        .find(|line| line.contains(" width=40 height=40"))
        .unwrap_or_else(|| panic!("the group records again at the new density: {log:?}"));
    assert!(record.starts_with("Record "), "{record}");
}

#[test]
fn the_contract_scenes_cover_every_opcode() {
    let scenes = [
        tree_scene().expect("the tree scene encodes"),
        direct_scene().expect("the direct scene encodes"),
    ];
    let logged: BTreeSet<&str> = scenes
        .iter()
        .flat_map(|scene| &scene.log)
        .map(|line| line.split(' ').next().unwrap_or_default())
        .collect();
    let missing: Vec<&str> = Op::ALL
        .iter()
        .map(|op| op.name())
        .filter(|name| !logged.contains(name))
        .collect();
    assert!(missing.is_empty(), "no contract scene encodes {missing:?}");
    for scene in &scenes {
        let frames = scene
            .log
            .iter()
            .filter(|line| line.starts_with("Frame "))
            .count();
        assert_eq!(frames, scene.frames.len(), "scene {}", scene.name);
    }
    if let Ok(dir) = std::env::var("HWUI_CONTRACT_DIR") {
        let dir = Path::new(&dir);
        std::fs::create_dir_all(dir).expect("the contract directory can be created");
        for scene in &scenes {
            write(dir, scene);
        }
    }
}

/// Style runs over a text with surrogate pairs and a shared family list: the
/// JVM half reads the packed request back and must print what
/// [`describe_paragraph`] and [`describe_run`] print from the request.
#[test]
fn text_runs_decode_to_the_runs_the_engine_packed() {
    let text = "Wave \u{1f30a} \u{e9}";
    let plain = {
        let mut literal = TextRun::new(0..5, 14.0, 400);
        literal.set_family(Some("Inter, 'Noto Sans CJK SC', sans-serif".to_owned()));
        literal.set_italic(false);
        literal.set_underline(false);
        literal.set_strikethrough(false);
        literal.set_foreground(None);
        literal.set_background(None);
        literal.set_line_height(None);
        literal.set_letter_spacing(0.0);
        literal
    };
    let runs = [
        plain.clone(),
        {
            let mut literal = plain.clone();
            literal.set_range(5..9);
            literal.set_family(None);
            literal.set_size(20.0);
            literal.set_weight(700);
            literal.set_italic(true);
            literal.set_underline(true);
            literal.set_foreground(Some(super::color::pack(0.0, 0.5, 1.0, 1.0)));
            literal.set_background(Some(super::color::pack(1.0, 1.0, 0.0, 0.5)));
            literal.set_line_height(Some(24.0));
            literal.set_letter_spacing(2.0);
            literal
        },
        {
            let mut literal = plain;
            literal.set_range(9..12);
            literal.set_strikethrough(true);
            literal
        },
    ];
    let index = Utf16Index::new(text).expect("the text indexes");
    let default_style = {
        let mut style = runs[0].clone();
        style.set_range(0..0);
        style
    };
    let request = {
        let mut literal = ShapeRequest::new(text, &runs, default_style);
        literal.set_locale("ja-JP");
        literal.set_max_width(Some(200.0));
        literal.set_max_lines(Some(2));
        literal.set_ellipsis(true);
        literal.set_alignment(TextAlignment::End);
        literal.set_right_to_left(true);
        literal.set_strict_families(true);
        literal
    };
    let packed = request.pack(&index).expect("the runs pack");
    assert_eq!(packed.families().len(), 1);
    let expected: String = std::iter::once(describe_paragraph(&request) + "\n")
        .chain(std::iter::once(
            describe_run(request.default_style(), &index) + "\n",
        ))
        .chain(runs.iter().map(|run| describe_run(run, &index) + "\n"))
        .collect();
    assert!(
        expected.contains("run 0..5 family=Inter|Noto Sans CJK SC|sans-serif"),
        "{expected}"
    );
    if let Ok(dir) = std::env::var("HWUI_CONTRACT_DIR") {
        let dir = Path::new(&dir);
        std::fs::create_dir_all(dir).expect("the contract directory can be created");
        let spans: Vec<String> = packed.spans().iter().map(ToString::to_string).collect();
        let wire = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            packed.locale(),
            packed.max_width(),
            packed.max_lines(),
            packed.paragraph(),
            packed.families().len(),
            packed.families().join("\n"),
            packed.span_count(),
            spans.join(" ")
        );
        std::fs::write(dir.join("text-runs.wire"), wire)
            .expect("the contract directory is writable");
        std::fs::write(dir.join("text-runs.expected"), expected)
            .expect("the contract directory is writable");
    }
}

#[test]
fn a_text_layout_is_released_once_no_content_draws_it() {
    let mut encoder = Encoder::new().expect("API 34 is supported");
    let layout = encoder.text_layouts().acquire().expect("an id is free");
    encoder
        .text_layouts()
        .register(layout, Rect::new(0.0, 0.0, 20.0, 10.0));
    let root = encoder.tree().root();
    let label = LayerId::new(201);
    let text = Picture::record(|r| r.text(TextLayoutId::new(u64::from(layout)), Affine::IDENTITY));
    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(label)),
            layer(LayerOp::Push {
                parent: root,
                child: label,
            }),
            layer(LayerOp::Content(label, Some(ContentOp::Replace(text)))),
        ]))
        .expect("the label commits");
    encoder.text_layouts().release(layout);
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the frame drawing the layout encodes");
    encoder
        .commit(changes(vec![layer(LayerOp::Content(
            label,
            Some(ContentOp::Replace(plain_picture())),
        ))]))
        .expect("the replacement commits");
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the frame after it encodes");
    let log = encoder.take_log();
    let at = |prefix: &str| -> Vec<usize> {
        log.iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with(prefix))
            .map(|(index, _)| index)
            .collect()
    };
    let (frames, texts, releases) = (at("Frame "), at("Text "), at("ReleaseTextLayout "));
    assert_eq!(frames.len(), 2, "{log:#?}");
    assert_eq!(texts.len(), 1, "{log:#?}");
    assert!(texts[0] < frames[1], "{log:#?}");
    assert_eq!(releases.len(), 1, "{log:#?}");
    assert!(releases[0] > frames[1], "{log:#?}");
}

/// The event log of one layer whose content is `picture`.
fn single_layer_log(picture: Picture) -> Result<Vec<String>, HwuiError> {
    let mut encoder = Encoder::new()?;
    let root = encoder.tree().root();
    let layer_id = LayerId::new(201);
    encoder.commit(changes(vec![
        layer(LayerOp::Create(layer_id)),
        layer(LayerOp::Push {
            parent: root,
            child: layer_id,
        }),
        layer(LayerOp::Content(
            layer_id,
            Some(ContentOp::Replace(picture)),
        )),
    ]))?;
    encoder.frame(Instant::now(), 1.0)?;
    Ok(encoder.take_log())
}

/// The `patches` operand of every `Mesh` op in `log`.
fn mesh_bands(log: &[String]) -> Vec<u32> {
    log.iter()
        .filter_map(|line| line.strip_prefix("Mesh "))
        .map(|line| {
            let patches = line
                .split(' ')
                .find_map(|field| field.strip_prefix("patches="))
                .expect("a mesh op carries its patch count");
            patches.parse().expect("the patch count is a number")
        })
        .collect()
}

#[test]
fn a_mesh_of_65536_vertices_encodes_in_bands_of_whole_records() {
    let fill = |mesh: MeshGradient| {
        Picture::record(|r| r.fill(Rect::new(0.0, 0.0, 2560.0, 2560.0), Paint::Mesh(mesh)))
    };
    let band = MESH_BAND_PATCHES;
    let whole = single_layer_log(fill(mesh(band, 1))).expect("a full band encodes");
    assert_eq!(mesh_bands(&whole), [band]);
    let split = single_layer_log(fill(mesh(band + 1, 1))).expect("two bands encode");
    assert_eq!(mesh_bands(&split), [band, 1]);
    // A 256 × 256 vertex grid: 65536 vertices, 255 × 255 patches.
    let largest = single_layer_log(fill(mesh(255, 255))).expect("the largest grid encodes");
    let bands = mesh_bands(&largest);
    assert_eq!(bands.iter().sum::<u32>(), 255 * 255);
    assert!(
        bands[..bands.len() - 1]
            .iter()
            .all(|&patches| patches == band)
    );
}

#[test]
fn a_folded_mesh_patch_is_refused_naming_it() {
    let mut points = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(0.0, 10.0),
        Point::new(10.0, 10.0),
    ];
    points.swap(2, 3);
    let colors = vec![color(1.0, 0.0, 0.0, 1.0); 4];
    let picture = Picture::record(|r| {
        r.fill(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Paint::Mesh(MeshGradient::new(1, 1, points, colors).expect("one patch, four vertices")),
        );
    });
    let error = single_layer_log(picture).expect_err("a bow-tie patch has no bilinear inverse");
    assert!(
        error.to_string().contains("row 0, column 0 folds"),
        "{error}"
    );
}

#[test]
fn a_mesh_painted_stroke_masks_the_mesh_into_its_coverage() {
    let picture = Picture::record(|r| {
        r.stroke(
            Circle::new((5.0, 5.0), 4.0),
            Stroke::new(2.0),
            Paint::Mesh(mesh(1, 1).interpolation(MeshColorInterpolation::Smoothstep)),
        );
    });
    let log = single_layer_log(picture).expect("a mesh stroke encodes");
    let position = |prefix: &str| {
        log.iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} in {log:#?}"))
    };
    // The mesh node composites SRC_IN onto the stroke's coverage.
    assert!(
        log.iter()
            .any(|line| line.starts_with("SetComposite") && line.contains(" blend=5 ")),
        "{log:#?}"
    );
    assert!(
        position("Mesh interpolation=1 ") < position("Stroke "),
        "{log:#?}"
    );
}

#[test]
fn a_tilt_animation_updates_node_camera_properties_without_re_recording() {
    let mut encoder = Encoder::new().expect("API 34 is supported");
    let root = encoder.tree().root();
    let card = LayerId::new(201);
    let perspective =
        cherenkov_record::Projective::perspective(800.0).expect("the distance is valid");
    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(card)),
            layer(LayerOp::Push {
                parent: root,
                child: card,
            }),
            layer(LayerOp::Pivot(card, prop(Vec2::new(40.0, 20.0)))),
            layer(LayerOp::Projection(card, perspective)),
            layer(LayerOp::Tilt(card, prop(Vec2::new(0.3, 0.0)))),
            layer(LayerOp::Content(
                card,
                Some(ContentOp::Replace(plain_picture())),
            )),
        ]))
        .expect("the card commits");
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the first frame encodes");
    let first = encoder.take_log();
    let tilted = |log: &[String]| {
        log.iter()
            .filter(|line| line.starts_with("SetTransform "))
            .any(|line| !line.contains("rotation_x=0 ") || !line.contains("rotation_y=0 "))
    };
    assert!(tilted(&first), "{first:#?}");
    let projective_concat = |line: &&String| {
        line.starts_with("Concat ") && !line.ends_with(",00000000,00000000,3f800000]")
    };
    assert!(
        !first.iter().any(|line| projective_concat(&line)),
        "{first:#?}"
    );

    encoder
        .commit(changes(vec![layer(LayerOp::Tilt(
            card,
            prop(Vec2::new(0.5, -0.2)),
        ))]))
        .expect("the new tilt commits");
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the second frame encodes");
    let second = encoder.take_log();
    assert!(tilted(&second), "{second:#?}");
    assert!(
        !second.iter().any(|line| line.starts_with("Record ")),
        "{second:#?}"
    );
}

#[test]
fn a_frame_writes_only_the_layers_an_op_or_a_running_animation_moved() {
    let mut encoder = Encoder::new().expect("API 34 is supported");
    let root = encoder.tree().root();
    let moving = LayerId::new(301);
    let still = LayerId::new(302);
    let mut ops = Vec::new();
    for id in [moving, still] {
        ops.push(layer(LayerOp::Create(id)));
        ops.push(layer(LayerOp::Push {
            parent: root,
            child: id,
        }));
        ops.push(layer(LayerOp::Content(
            id,
            Some(ContentOp::Replace(plain_picture())),
        )));
    }
    encoder.commit(changes(ops)).expect("the layers commit");
    let start = Instant::now();
    encoder.frame(start, 1.0).expect("the first frame encodes");
    encoder.take_log();
    let moving_node = encoder.node(moving).expect("the moving layer is mirrored");
    let still_node = encoder.node(still).expect("the still layer is mirrored");
    let names = |log: &[String], node: u32| {
        log.iter()
            .any(|line| line.split(' ').any(|field| field == format!("node={node}")))
    };

    encoder
        .commit(changes(vec![layer(LayerOp::Opacity(
            moving,
            Prop {
                target: 0.0,
                animation: Some(Curve::linear(Duration::from_secs(1)).into()),
                start: None,
            },
        ))]))
        .expect("the fade commits");
    encoder.frame(start, 1.0).expect("the fade starts");
    let mut fading = encoder.take_log();
    encoder
        .frame(start + Duration::from_millis(500), 1.0)
        .expect("the fade steps");
    fading.extend(encoder.take_log());
    assert!(
        fading
            .iter()
            .any(|line| line.starts_with(&format!("SetAlpha node={moving_node} "))),
        "{fading:#?}"
    );
    assert!(!names(&fading, still_node), "{fading:#?}");
    assert!(
        !fading.iter().any(|line| line.starts_with("Record ")),
        "{fading:#?}"
    );

    encoder
        .frame(start + Duration::from_secs(2), 1.0)
        .expect("the fade settles");
    let settled = encoder.take_log();
    assert!(!names(&settled, still_node), "{settled:#?}");
    encoder
        .frame(start + Duration::from_secs(3), 1.0)
        .expect("an idle frame encodes");
    let idle = encoder.take_log();
    assert!(!idle.iter().any(|line| line.contains("node=")), "{idle:#?}");
}

#[test]
fn a_child_blend_change_isolates_its_parent() {
    let mut encoder = Encoder::new().expect("API 34 is supported");
    let root = encoder.tree().root();
    let group = LayerId::new(311);
    let child = LayerId::new(312);
    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(group)),
            layer(LayerOp::Push {
                parent: root,
                child: group,
            }),
            layer(LayerOp::Create(child)),
            layer(LayerOp::Push {
                parent: group,
                child,
            }),
            layer(LayerOp::Content(
                child,
                Some(ContentOp::Replace(plain_picture())),
            )),
        ]))
        .expect("the layers commit");
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the first frame encodes");
    encoder.take_log();
    let group_node = encoder.node(group).expect("the group is mirrored");

    // Only the child's outer stamp moves; the group must still isolate.
    encoder
        .commit(changes(vec![layer(LayerOp::Blend(
            child,
            BlendMode::Multiply,
        ))]))
        .expect("the blend commits");
    encoder
        .frame(Instant::now(), 1.0)
        .expect("the blended frame encodes");
    let log = encoder.take_log();
    assert!(
        log.iter().any(|line| {
            line.starts_with(&format!("SetComposite node={group_node} "))
                && line.split(' ').any(|field| field == "layer=1")
        }),
        "{log:#?}"
    );
}

// ---- HwuiSurface: queue -> encoder integration ----

/// A hidden surface stashes commits inline; restoring it replays them in
/// order, reusing the retained nodes — and a dropped layer releases its
/// node on the next frame.
#[test]
fn surface_preserves_hidden_transaction_order_and_reuses_nodes() {
    let wakes = std::rc::Rc::new(Cell::new(0usize));
    let counter = std::rc::Rc::clone(&wakes);
    let mut surface = HwuiSurface::new(SurfaceId::new(7), move || {
        counter.set(counter.get() + 1);
    })
    .expect("api 34 encodes");
    let shared = surface.shared().clone();
    let root = Shared::root(&shared);
    let child = Shared::layer(&shared);
    let child_id = child.id();
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].push(&child);
        tx[&child]
            .layout_size(kurbo::Size::new(10.0, 10.0))
            .record(|c| {
                c.fill(
                    kurbo::Rect::new(0.0, 0.0, 20.0, 20.0),
                    color(1.0, 0.0, 0.0, 1.0),
                );
            });
    });
    let mut time = Instant::now();
    let _ = surface.frame(time, 1.0).expect("the first frame encodes");
    let child_node = surface.encoder().node(child.id());
    assert!(child_node.is_some());
    assert!(
        !surface.has_pending(),
        "the first frame consumed its changes"
    );
    let _ = surface.take_log();

    // Hiding stashes commits inline: two edits and a clear queue, no wake.
    surface.set_hidden(true);
    wakes.set(0);
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&child].opacity(0.25f32);
    });
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&child].opacity(0.75f32);
    });
    shared.borrow_mut().set_clear(color(0.0, 0.0, 1.0, 1.0));
    assert_eq!(wakes.get(), 0, "hidden commits do not request frames");
    assert!(surface.has_pending(), "hidden commits leave demand queued");

    // Restore: exactly one wake, and again-hide/show still wakes once.
    surface.set_hidden(false);
    assert_eq!(wakes.get(), 1);
    surface.set_hidden(false);
    assert_eq!(
        wakes.get(),
        1,
        "an already-visible surface does not wake again"
    );

    time += std::time::Duration::from_millis(1);
    let frame = surface.frame(time, 1.0).expect("the restore frame encodes");
    assert!(frame.clear().is_some(), "the queued clear rides the frame");
    assert!(!frame.content_animating());
    assert!(frame.sampling().rate.is_none());
    assert!(
        !surface.has_pending(),
        "the restore frame consumed its changes"
    );
    assert_eq!(
        surface.encoder().tree().layer(child_id).opacity,
        0.75f32,
        "the last queued edit wins"
    );
    assert_eq!(
        surface.encoder().node(child_id),
        child_node,
        "the node is reused"
    );
    let log = surface.take_log();
    assert!(log.iter().any(|op| op.starts_with("SetAlpha ")), "{log:?}");
    assert!(
        !log.iter()
            .any(|op| op.starts_with("CreateNode ") || op.starts_with("Record ")),
        "{log:?}"
    );

    // A quiet frame encodes no node ops and reports no animation.
    time += std::time::Duration::from_millis(1);
    let frame = surface.frame(time, 1.0).expect("a quiet frame encodes");
    assert!(!frame.content_animating());
    assert!(frame.sampling().rate.is_none());
    let log = surface.take_log();
    assert!(
        !log.iter().any(|op| op.starts_with("CreateNode ")
            || op.starts_with("Record ")
            || op.starts_with("SetAlpha ")),
        "{log:?}"
    );

    // Dropping the last child releases its node on the next frame.
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].remove(&child);
    });
    drop(child);
    time += std::time::Duration::from_millis(1);
    let _ = surface.frame(time, 1.0).expect("the removal frame encodes");
    assert_eq!(surface.encoder().node(child_id), None);
    let log = surface.take_log();
    assert!(
        log.iter().any(|op| op.starts_with("ReleaseNode ")),
        "{log:?}"
    );
}

/// `content_animating` describes the submitted commit, not a sticky flag:
/// a quiet follow-up frame reports none.
#[test]
fn content_animation_demand_belongs_to_the_submitted_frame() {
    let mut encoder = Encoder::new().expect("api 34 encodes");
    let mut animated = changes(Vec::new());
    animated.animating = true;
    let _ = encoder
        .commit(animated)
        .expect("the animated commit encodes");
    let first = encoder.frame(Instant::now(), 1.0).expect("frame one");
    assert!(first.content_animating());
    let second = encoder.frame(Instant::now(), 1.0).expect("frame two");
    assert!(
        !second.content_animating(),
        "an empty drain reports no animation"
    );
}

/// The `Fill` lines of a frame's event log: what a layer's list painted.
fn fills(log: &[String]) -> Vec<&String> {
    log.iter()
        .filter(|line| line.starts_with("Fill "))
        .collect()
}

/// A keyframed operand runs on HWUI as on Cherenkov: each frame re-records
/// the layer's list with the record-side sample, the commit reports content
/// animation, and the source records once.
#[test]
fn a_keyframed_operand_records_the_sampled_frames() {
    use cherenkov_record::{KeyframeAnimation, Keyframes, Repeat};
    use nami::SignalExt as _;

    let solid = |r, g, b| Paint::Solid(color(r, g, b, 1.0));
    let cycle = Duration::from_millis(400);
    let keyframes = Keyframes::new(cycle, solid(1.0, 0.0, 0.0))
        .then(0.5, Curve::linear(cycle), solid(0.0, 1.0, 0.0))
        .then(1.0, Curve::ease_in_out(cycle), solid(0.0, 0.0, 1.0));
    // A fresh surface holding one 20×20 fill of `paint`.
    let surface_with = |id: u64, paint: Live<Paint>, recordings: &Cell<u32>| {
        let surface = HwuiSurface::new(SurfaceId::new(id), || {}).expect("api 34 encodes");
        let shared = surface.shared().clone();
        let root = Shared::root(&shared);
        let layer = Shared::layer(&shared);
        Shared::run_transaction(&shared, None, None, |tx| {
            tx[&root].push(&layer);
            tx[&layer]
                .layout_size(kurbo::Size::new(20.0, 20.0))
                .record(|c| {
                    recordings.set(recordings.get() + 1);
                    c.fill(Rect::new(0.0, 0.0, 20.0, 20.0), paint);
                });
        });
        (surface, layer)
    };

    let paint = nami::binding(solid(0.0, 0.0, 0.0));
    let recordings = Cell::new(0);
    let (mut animated, layer) = surface_with(
        12,
        paint
            .with(KeyframeAnimation::new(keyframes.clone(), Repeat::Forever))
            .into(),
        &recordings,
    );
    let t0 = Instant::now();
    let _ = animated.frame(t0, 1.0).expect("the first frame encodes");
    paint.set(solid(1.0, 1.0, 1.0));
    let start = t0 + Duration::from_millis(8);
    let _ = animated
        .frame(start, 1.0)
        .expect("the track's first frame encodes");
    let _ = animated.take_log();
    for frame in [7u32, 20, 31, 55, 101] {
        let t = start + Duration::from_secs(frame.into()) / 120;
        let encoded = animated.frame(t, 1.0).expect("a keyframe frame encodes");
        assert!(
            encoded.content_animating(),
            "frame {frame}: a forever track keeps the frame loop awake"
        );
        let log = animated.take_log();
        let expected = keyframes
            .sample(t - start, Repeat::Forever)
            .expect("a forever track runs");
        let (mut reference, _reference_layer) =
            surface_with(13, Fixed(expected).into(), &Cell::new(0));
        let _ = reference.frame(t, 1.0).expect("the reference encodes");
        let reference_log = reference.take_log();
        assert!(!fills(&log).is_empty(), "frame {frame}: {log:?}");
        assert_eq!(
            fills(&log),
            fills(&reference_log),
            "frame {frame}: HWUI drew the record-side sample"
        );
    }
    assert_eq!(recordings.get(), 1, "running keyframes record nothing");

    // Detached with its handle alive, the layer's track is not sampled
    // and asks for no frame.
    let shared = animated.shared().clone();
    let root = Shared::root(&shared);
    Shared::run_transaction(&shared, None, None, |tx| {
        tx[&root].remove(&layer);
    });
    let detached = animated
        .frame(start + Duration::from_secs(102) / 120, 1.0)
        .expect("the detaching frame encodes");
    assert!(
        !detached.content_animating(),
        "a detached track keeps no frame loop awake"
    );
}

/// Keyframed layer properties run on HWUI as its other animated layer
/// properties do: the tree samples them each frame and the encoder writes
/// the sampled transform and alpha, matching a layer set to those values.
#[test]
fn keyframed_layer_properties_set_the_sampled_frames() {
    use cherenkov_record::{KeyframeAnimation, Keyframes, Repeat, Spring};
    use nami::SignalExt as _;

    let cycle = Duration::from_millis(600);
    let spin = Keyframes::new(cycle, 0.0_f64)
        .then(0.5, Curve::ease_in(cycle), std::f64::consts::PI)
        .then(1.0, Spring::bouncy(), TAU);
    let fade = Keyframes::new(cycle, 1.0_f32)
        .then(0.5, Curve::linear(cycle), 0.25)
        .then(1.0, Curve::ease_out(cycle), 1.0);
    // A fresh surface holding one layer with `rotation` and `opacity`.
    let surface_with = |id: u64, rotation: Live<f64>, opacity: Live<f32>| {
        let surface = HwuiSurface::new(SurfaceId::new(id), || {}).expect("api 34 encodes");
        let shared = surface.shared().clone();
        let root = Shared::root(&shared);
        let layer = Shared::layer(&shared);
        Shared::run_transaction(&shared, None, None, |tx| {
            tx[&root].push(&layer);
            tx[&layer]
                .layout_size(kurbo::Size::new(20.0, 20.0))
                .rotation(rotation)
                .opacity(opacity)
                .record(|c| {
                    c.fill(Rect::new(0.0, 0.0, 20.0, 20.0), color(1.0, 1.0, 1.0, 1.0));
                });
        });
        (surface, layer)
    };
    // The lines that place and fade `layer`'s node.
    let properties = |surface: &HwuiSurface, layer: &cherenkov_record::Layer, log: &[String]| {
        let node = surface
            .encoder()
            .node(layer.id())
            .expect("the layer has a node");
        let (transform, alpha) = (
            format!("SetTransform node={node} "),
            format!("SetAlpha node={node} "),
        );
        log.iter()
            .filter(|line| line.starts_with(&transform) || line.starts_with(&alpha))
            .cloned()
            .collect::<Vec<_>>()
    };

    let rotation = nami::binding(0.0_f64);
    let opacity = nami::binding(1.0_f32);
    let (mut animated, layer) = surface_with(
        14,
        rotation
            .with(KeyframeAnimation::new(spin.clone(), Repeat::Forever))
            .into(),
        opacity
            .with(KeyframeAnimation::new(fade.clone(), Repeat::Forever))
            .into(),
    );
    let t0 = Instant::now();
    let _ = animated.frame(t0, 1.0).expect("the first frame encodes");
    rotation.set(0.0);
    opacity.set(1.0);
    let start = t0 + Duration::from_millis(8);
    let _ = animated
        .frame(start, 1.0)
        .expect("the tracks' first frame encodes");
    let _ = animated.take_log();
    let node = animated
        .encoder()
        .node(layer.id())
        .expect("the keyframed layer has a node");
    let rerecorded = format!("Record node={node} ");
    for frame in [9u32, 30, 47, 66, 101] {
        let t = start + Duration::from_secs(frame.into()) / 120;
        let encoded = animated.frame(t, 1.0).expect("a keyframe frame encodes");
        assert!(
            encoded.sampling().rate.is_some(),
            "frame {frame}: forever tracks keep the frame loop awake"
        );
        let log = animated.take_log();
        let angle = spin.sample(t - start, Repeat::Forever).expect("forever");
        let alpha = fade.sample(t - start, Repeat::Forever).expect("forever");
        let (mut reference, reference_layer) =
            surface_with(15, Fixed(angle).into(), Fixed(alpha).into());
        let _ = reference.frame(t, 1.0).expect("the reference encodes");
        let reference_log = reference.take_log();
        let placed = properties(&animated, &layer, &log);
        assert_eq!(placed.len(), 2, "frame {frame}: {log:?}");
        assert_eq!(
            placed,
            properties(&reference, &reference_layer, &reference_log),
            "frame {frame}: HWUI placed the tree's sample"
        );
        // The parent re-records as its child's ink moves, as for any
        // animated rotation; the keyframed layer's own list does not.
        assert!(
            !log.iter().any(|line| line.starts_with(&rerecorded)),
            "frame {frame}: a property track re-records nothing: {log:?}"
        );
    }
}

/// The native-view hit query answers the topmost platform view drawn at the
/// point, through ancestor clip, scroll and transform: a view in a later
/// layer outranks one beneath it, self-drawn ink painted above a view never
/// hides it (whether an interactive target does is the renderer's rule), and
/// an invisible-opacity layer is not hit at all.
#[test]
fn tree_native_hit_follows_order_clip_scroll_and_transform() {
    let mut encoder = Encoder::new().unwrap();
    let root = encoder.tree().root();
    let native = LayerId::new(201);
    let decoration = LayerId::new(202);
    let top = LayerId::new(203);
    encoder
        .commit(changes(vec![
            layer(LayerOp::Translation(root, prop(Vec2::new(40., 50.)))),
            layer(clip(root, ShapeData::Rect(Rect::new(0., 0., 30., 30.)))),
            layer(LayerOp::ScrollOffset(root, prop(Vec2::new(2., 3.)))),
            layer(LayerOp::Create(native)),
            layer(LayerOp::Push {
                parent: root,
                child: native,
            }),
            layer(LayerOp::Create(decoration)),
            layer(LayerOp::Push {
                parent: root,
                child: decoration,
            }),
            layer(LayerOp::Content(
                decoration,
                Some(ContentOp::Replace(plain_picture())),
            )),
        ]))
        .unwrap();
    encoder.set_platform_views(&[PlatformViewBinding::new(
        native,
        9,
        Rect::new(0., 0., 20., 20.),
    )]);
    let now = Instant::now();
    encoder.frame(now, 1.).unwrap();
    assert_eq!(
        encoder.platform_view_at(Point::new(43., 54.)).unwrap(),
        Some(9),
        "the decoration's ink at local 5,7 does not hide the view beneath it"
    );
    assert_eq!(
        encoder.platform_view_at(Point::new(53., 64.)).unwrap(),
        Some(9),
        "native view covers local 15,17"
    );
    assert_eq!(
        encoder.platform_view_at(Point::new(73., 64.)).unwrap(),
        None,
        "ancestor clip excludes the point"
    );
    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(top)),
            layer(LayerOp::Push {
                parent: root,
                child: top,
            }),
        ]))
        .unwrap();
    encoder.set_platform_views(&[
        PlatformViewBinding::new(native, 9, Rect::new(0., 0., 20., 20.)),
        PlatformViewBinding::new(top, 10, Rect::new(0., 0., 10., 10.)),
    ]);
    encoder.frame(now, 1.).unwrap();
    assert_eq!(
        encoder.platform_view_at(Point::new(43., 54.)).unwrap(),
        Some(10),
        "the later layer's view outranks the one beneath it"
    );
    assert_eq!(
        encoder.platform_view_at(Point::new(53., 64.)).unwrap(),
        Some(9),
        "outside the top view, the view beneath answers"
    );
    encoder
        .commit(changes(vec![layer(LayerOp::Opacity(native, prop(0.)))]))
        .unwrap();
    encoder.frame(now, 1.).unwrap();
    assert_eq!(
        encoder.platform_view_at(Point::new(43., 54.)).unwrap(),
        Some(10)
    );
    assert_eq!(
        encoder.platform_view_at(Point::new(53., 64.)).unwrap(),
        None,
        "an invisible layer's view is not hit"
    );
}

/// The shared mount commits through `HwuiTarget` end to end: a staged
/// solid-red rectangle reaches the frame as a real `Fill` on the node's
/// `RenderNode`, and a commit with no tree change reuses it, emitting no
/// create, record or fill again.
#[test]
fn the_hwui_mount_commits_and_reuses_its_nodes() {
    use crate::renderer::mount::{Mount, hwui::HwuiHost};

    let mut surface = HwuiSurface::new(SurfaceId::new(8), || {}).expect("an empty root encodes");
    let registry = std::rc::Rc::new(cherenkov_record::MaterialRegistry::default());
    let backend = std::rc::Rc::new(crate::hwui::HwuiResources::new(
        Box::new(crate::hwui::platform::tests::Fake::default()),
        surface.encoder().registry().clone(),
        surface.encoder().effects().clone(),
        surface.encoder().backdrops().clone(),
    ));
    let host = HwuiHost::new(
        backend,
        std::rc::Rc::clone(&registry),
        std::sync::Arc::new(|| {}),
    );
    let mut mount = Mount::<HwuiTarget, crate::text::ParleyEngine>::new(
        std::rc::Rc::clone(surface.shared()),
        &registry,
    );

    // A real painted node: a detached cell staging a solid-red rect.
    let node = crate::renderer::mount::NodeCore::<crate::text::ParleyEngine>::detached();
    let mut program = crate::renderer::mount::ProgramBuilder::new(std::rc::Rc::clone(&node.cell));
    program.run().fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        &peniko::Brush::Solid(peniko::Color::from_rgb8(255, 0, 0)),
        None,
        &kurbo::Rect::new(0., 0., 20., 20.),
    );
    node.retained.stage(program.finish());

    let mut wakes = |_cell: &std::rc::Rc<
        crate::renderer::mount::NodeCell<crate::text::ParleyEngine>,
    >| { unreachable!("no mounted root carries a producer") };
    let mut scene_frames = crate::renderer::mount::SceneFrames::default();
    mount.commit(
        &host,
        kurbo::Affine::IDENTITY,
        1.0,
        std::slice::from_ref(&node.cell),
        crate::renderer::mount::CommitReports {
            wakes: &mut wakes,
            scene_frames: &mut scene_frames,
        },
        None,
    );
    let _ = surface
        .frame(Instant::now(), 1.0)
        .expect("the mount frame encodes");
    let frame_node = node
        .retained
        .layers
        .borrow()
        .as_ref()
        .expect("the mount lowered the node")
        .frame()
        .id();
    let node_wire = surface.encoder().node(frame_node);
    let log = surface.take_log();
    assert!(
        log.iter().any(|op| op.starts_with("CreateNode ")),
        "{log:?}"
    );
    assert!(log.iter().any(|op| op.starts_with("Record ")), "{log:?}");
    assert!(log.iter().any(|op| op.starts_with("Fill ")), "{log:?}");

    mount.commit(
        &host,
        kurbo::Affine::IDENTITY,
        1.0,
        std::slice::from_ref(&node.cell),
        crate::renderer::mount::CommitReports {
            wakes: &mut wakes,
            scene_frames: &mut scene_frames,
        },
        None,
    );
    let _ = surface
        .frame(Instant::now(), 1.0)
        .expect("the quiet frame encodes");
    assert_eq!(
        surface.encoder().node(frame_node),
        node_wire,
        "the node is reused"
    );
    let log = surface.take_log();
    assert!(
        !log.iter().any(|op| {
            op.starts_with("CreateNode ") || op.starts_with("Record ") || op.starts_with("Fill ")
        }),
        "{log:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the test reads as one staged sequence; splitting it would scatter the scenario it asserts on"
)]
fn platform_view_node_keeps_parent_composition() {
    fn binding_node(log: &[String]) -> u32 {
        log.iter()
            .find_map(|line| {
                line.strip_prefix("BindPlatformView node=")
                    .and_then(|fields| fields.split(' ').next())
            })
            .expect("a platform binding was emitted")
            .parse()
            .expect("a dense node id")
    }

    let mut encoder = Encoder::new().unwrap();
    let root = encoder.tree().root();
    let parent = LayerId::new(201);
    let leaf = LayerId::new(202);
    let backing = Picture::record(|r| {
        r.fill(
            Rect::new(0.0, 0.0, 100.0, 100.0),
            Paint::Solid(color(1.0, 1.0, 1.0, 1.0)),
        );
    });
    encoder
        .commit(changes(vec![
            layer(LayerOp::Content(root, Some(ContentOp::Replace(backing)))),
            layer(LayerOp::Create(parent)),
            layer(LayerOp::Push {
                parent: root,
                child: parent,
            }),
            layer(LayerOp::Opacity(parent, prop(0.5))),
            layer(clip(
                parent,
                ShapeData::Rect(Rect::new(0.0, 0.0, 80.0, 80.0)),
            )),
            layer(LayerOp::Create(leaf)),
            layer(LayerOp::Push {
                parent,
                child: leaf,
            }),
        ]))
        .unwrap();
    encoder.set_platform_views(&[PlatformViewBinding::new(
        leaf,
        9,
        Rect::new(0.0, 0.0, 20.0, 20.0),
    )]);
    let now = Instant::now();
    encoder.frame(now, 1.0).unwrap();
    let first = encoder.take_log();
    let native_node = binding_node(&first);
    let parent_node = encoder.node(parent).expect("the parent is mirrored");
    assert!(
        first
            .iter()
            .any(|line| line == &format!("DrawNode node={native_node}")),
        "{first:?}"
    );
    assert_eq!(encoder.tree().layer(parent).opacity, 0.5);
    assert!(encoder.tree().layer(parent).clip.is_some());

    encoder
        .commit(changes(vec![layer(LayerOp::Opacity(parent, prop(0.75)))]))
        .unwrap();
    encoder.frame(now, 1.0).unwrap();
    let alpha = encoder.take_log();
    assert!(
        alpha.iter().any(|line| line.starts_with("SetAlpha ")),
        "{alpha:?}"
    );
    assert!(
        !alpha
            .iter()
            .any(|line| line.starts_with("Record ") || line.starts_with("BindPlatformView ")),
        "{alpha:?}"
    );

    encoder
        .commit(changes(vec![layer(LayerOp::Translation(
            parent,
            prop(Vec2::new(3.0, 4.0)),
        ))]))
        .unwrap();
    encoder.frame(now, 1.0).unwrap();
    let moved = encoder.take_log();
    assert_eq!(binding_node(&moved), native_node);
    assert!(
        moved.iter().any(|line| line
            == &format!("SetPosition node={parent_node} left=3 top=4 right=23 bottom=24 clip=0")),
        "{moved:?}"
    );
    assert!(
        !moved.iter().any(|line| line.starts_with("Record ")),
        "{moved:?}"
    );

    encoder.set_platform_views(&[]);
    encoder
        .commit(changes(vec![
            layer(LayerOp::Detach {
                parent,
                child: leaf,
            }),
            layer(LayerOp::Remove(leaf)),
        ]))
        .unwrap();
    encoder.frame(now, 1.0).unwrap();
    let removed = encoder.take_log();
    assert!(
        removed
            .iter()
            .any(|line| line == &format!("ReleaseNode node={native_node}")),
        "{removed:?}"
    );
    assert!(
        !removed
            .iter()
            .any(|line| line.starts_with("BindPlatformView ")),
        "{removed:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end mount + frame assertion across all six level/scheme combinations"
)]
fn within_window_materials_mount_and_emit_luma_curve_then_blur() {
    use crate::renderer::material::{CAPTURE_SCALE, MaterialRuntime, WithinWindowLevel};
    use crate::renderer::mount::{MaterialRequest, Mount, hwui::HwuiHost};
    use waterui_controls::theme::ColorScheme;

    let levels = [
        (WithinWindowLevel::Regular, ColorScheme::Light),
        (WithinWindowLevel::Regular, ColorScheme::Dark),
        (WithinWindowLevel::Thick, ColorScheme::Light),
        (WithinWindowLevel::Thick, ColorScheme::Dark),
        (WithinWindowLevel::UltraThick, ColorScheme::Light),
        (WithinWindowLevel::UltraThick, ColorScheme::Dark),
    ];

    for (level, scheme) in levels {
        let mut surface = HwuiSurface::new(SurfaceId::new(10), || {}).unwrap();
        let registry = std::rc::Rc::new(cherenkov_record::MaterialRegistry::default());
        let backend = std::rc::Rc::new(crate::hwui::HwuiResources::new(
            Box::new(crate::hwui::platform::tests::Fake::default()),
            surface.encoder().registry().clone(),
            surface.encoder().effects().clone(),
            surface.encoder().backdrops().clone(),
        ));
        let host = HwuiHost::new(
            backend,
            std::rc::Rc::clone(&registry),
            std::sync::Arc::new(|| {}),
        );
        let mut mount = Mount::<HwuiTarget, crate::text::ParleyEngine>::new(
            std::rc::Rc::clone(surface.shared()),
            &registry,
        );

        let bg = crate::renderer::mount::NodeCore::<crate::text::ParleyEngine>::detached();
        let mut bg_prog = crate::renderer::mount::ProgramBuilder::new(std::rc::Rc::clone(&bg.cell));
        bg_prog.run().fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            &peniko::Brush::Solid(peniko::Color::from_rgb8(230, 38, 38)),
            None,
            &kurbo::Rect::new(0.0, 0.0, 160.0, 120.0),
        );
        bg.retained.stage(bg_prog.finish());

        let mat = crate::renderer::mount::NodeCore::<crate::text::ParleyEngine>::detached();
        let mut mat_prog =
            crate::renderer::mount::ProgramBuilder::new(std::rc::Rc::clone(&mat.cell));
        mat_prog.program_mut().clip = Some(ShapeData::Rect(Rect::new(0.0, 0.0, 160.0, 120.0)));
        mat_prog.program_mut().material = Some(MaterialRequest {
            scope: None,
            level,
            scheme,
            bounds: Rect::new(0.0, 0.0, 160.0, 120.0),
            visible: true,
        });
        mat.retained.stage(mat_prog.finish());

        let roots = [std::rc::Rc::clone(&bg.cell), std::rc::Rc::clone(&mat.cell)];
        surface
            .shared()
            .borrow_mut()
            .set_clear(color(1.0, 1.0, 1.0, 1.0));
        let mut wakes = |_cell: &std::rc::Rc<
            crate::renderer::mount::NodeCell<crate::text::ParleyEngine>,
        >| { unreachable!("no mounted root carries a producer") };
        let mut scene_frames = crate::renderer::mount::SceneFrames::default();
        mount.commit(
            &host,
            Affine::IDENTITY,
            2.0,
            &roots,
            crate::renderer::mount::CommitReports {
                wakes: &mut wakes,
                scene_frames: &mut scene_frames,
            },
            None,
        );

        surface.frame(Instant::now(), 2.0).unwrap();
        let log = surface.take_log();

        let runtime = MaterialRuntime::new(level, scheme);
        let tone = runtime.tone();
        let expected_sigma = f64::from(runtime.sigma()) * 2.0 * f64::from(CAPTURE_SCALE);
        let expected_radius =
            super::geometry::narrow(((expected_sigma - 0.5) / 0.577_35).max(1e-3));

        // Verify colour-then-blur DefineEffect (stage 0 = LUMA_CURVE, stage 1 = BLUR).
        let define = log
            .iter()
            .find(|line| line.starts_with("DefineEffect "))
            .unwrap_or_else(|| panic!("expected DefineEffect for {level:?}/{scheme:?}: {log:?}"));
        assert!(
            define.contains(&format!(
                "stages=2 kind={} v0={:08x} v1={:08x} v2={:08x} v3={:08x} v4={:08x} v5={:08x} v6={:08x}",
                effect_kind::LUMA_CURVE,
                tone.curve[0].to_bits(),
                tone.curve[1].to_bits(),
                tone.curve[2].to_bits(),
                tone.curve[3].to_bits(),
                tone.amount.to_bits(),
                tone.chroma.to_bits(),
                tone.offset.to_bits(),
            )),
            "luma-curve stage mismatch for {level:?}/{scheme:?}: {define}"
        );
        assert!(
            define.contains(&format!(
                "kind={} v0={:08x}",
                effect_kind::BLUR,
                expected_radius.to_bits()
            )),
            "blur stage mismatch for {level:?}/{scheme:?}: {define}"
        );

        // Capture node is sized at quarter of 320x240 device px = 80x60.
        let set_effect = log
            .iter()
            .find(|line| line.starts_with("SetEffect ") && !line.contains("effect=4294967295"))
            .unwrap_or_else(|| panic!("expected capture node SetEffect: {log:?}"));
        let capture_node: u32 = set_effect
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("node="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            log.iter().any(|line| {
                line == &format!(
                    "SetPosition node={capture_node} left=0 top=0 right=80 bottom=60 clip=0"
                )
            }),
            "capture node should span 80x60 quarter-res px: {log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line == &format!("DrawNode node={capture_node}")),
            "material layer should draw the capture node: {log:?}"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "multi-frame lifecycle test covering shared capture, idle reuse, overlay isolation, and ordered release"
)]
fn material_group_shares_one_capture_stops_at_anchor_and_releases_in_order() {
    use crate::hwui::MaterialBackdropSpec;
    use cherenkov_record::BackdropSample;

    let mut encoder = Encoder::new().unwrap();
    let root = encoder.tree().root();
    let bg = LayerId::new(301);
    let anchor = LayerId::new(302);
    let card_a = LayerId::new(303);
    let card_b = LayerId::new(304);
    let overlay = LayerId::new(305);

    let group = encoder
        .backdrops()
        .register(MaterialBackdropSpec {
            curve: [0.9, 0.83, 0.925, 0.815],
            amount: 0.75,
            chroma: 0.375,
            offset: 0.1,
            sigma_pt: 29.5,
            capture_scale: 0.25,
            display_scale: 2.0,
            canvas: None,
            anchor: Some(anchor),
        })
        .unwrap();

    let solid = |r: f32, g: f32, b: f32, w: f64, h: f64| {
        Picture::record(|rec| {
            rec.fill(Rect::new(0.0, 0.0, w, h), Paint::Solid(color(r, g, b, 1.0)));
        })
    };

    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(bg)),
            layer(LayerOp::Push {
                parent: root,
                child: bg,
            }),
            layer(LayerOp::Content(
                bg,
                Some(ContentOp::Replace(solid(0.8, 0.2, 0.2, 200.0, 200.0))),
            )),
            layer(LayerOp::Create(anchor)),
            layer(LayerOp::Push {
                parent: root,
                child: anchor,
            }),
            layer(LayerOp::Create(card_a)),
            layer(LayerOp::Push {
                parent: root,
                child: card_a,
            }),
            layer(LayerOp::Translation(card_a, prop(Vec2::new(20.0, 20.0)))),
            layer(clip(
                card_a,
                ShapeData::Rect(Rect::new(0.0, 0.0, 60.0, 40.0)),
            )),
            layer(LayerOp::Backdrop(
                card_a,
                Some(Retarget {
                    target: BackdropSample::new(group.id()),
                    animation: None,
                    start: None,
                }),
            )),
            layer(LayerOp::Create(card_b)),
            layer(LayerOp::Push {
                parent: root,
                child: card_b,
            }),
            layer(LayerOp::Translation(card_b, prop(Vec2::new(50.0, 40.0)))),
            layer(clip(
                card_b,
                ShapeData::Rect(Rect::new(0.0, 0.0, 60.0, 40.0)),
            )),
            layer(LayerOp::Backdrop(
                card_b,
                Some(Retarget {
                    target: BackdropSample::new(group.id()),
                    animation: None,
                    start: None,
                }),
            )),
            layer(LayerOp::Create(overlay)),
            layer(LayerOp::Push {
                parent: root,
                child: overlay,
            }),
            layer(LayerOp::Content(
                overlay,
                Some(ContentOp::Replace(solid(0.0, 0.0, 1.0, 10.0, 10.0))),
            )),
        ]))
        .unwrap();

    let now = Instant::now();
    encoder.frame(now, 2.0).unwrap();
    let first = encoder.take_log();

    let bg_node = encoder.node(bg).unwrap();
    let first_card_node = encoder.node(card_a).unwrap();
    let second_card_node = encoder.node(card_b).unwrap();
    let overlay_node = encoder.node(overlay).unwrap();

    // Exactly one DefineEffect and one capture node shared by both cards.
    assert_eq!(
        first
            .iter()
            .filter(|line| line.starts_with("DefineEffect "))
            .count(),
        1,
        "{first:?}"
    );
    let capture_node: u32 = first
        .iter()
        .find(|line| line.starts_with("SetEffect "))
        .unwrap()
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("node="))
        .unwrap()
        .parse()
        .unwrap();

    // Capture node draws `bg_node`, and draws neither `card_a`, `card_b`, nor `overlay`.
    let cap_start = first
        .iter()
        .position(|line| line.starts_with(&format!("Record node={capture_node} ")))
        .expect("capture node was recorded");
    let cap_end = cap_start
        + first[cap_start..]
            .iter()
            .position(|line| line == "EndRecord")
            .unwrap();
    let cap_ops = &first[cap_start..=cap_end];
    assert!(
        cap_ops
            .iter()
            .any(|line| line == &format!("DrawNode node={bg_node}")),
        "capture should draw preceding bg: {cap_ops:?}"
    );
    for forbidden in [first_card_node, second_card_node, overlay_node] {
        assert!(
            !cap_ops
                .iter()
                .any(|line| line == &format!("DrawNode node={forbidden}")),
            "capture must not draw layer node {forbidden}: {cap_ops:?}"
        );
    }

    // Both card_a and card_b draw the shared capture node.
    assert_eq!(
        first
            .iter()
            .filter(|line| *line == &format!("DrawNode node={capture_node}"))
            .count(),
        2,
        "{first:?}"
    );

    // Idle frame re-records nothing.
    encoder.frame(now, 2.0).unwrap();
    let idle = encoder.take_log();
    assert!(
        !idle.iter().any(|line| line.starts_with("Record ")),
        "idle frame should not re-record: {idle:?}"
    );

    // Changing overlay (after cards) does not re-record the capture node.
    encoder
        .commit(changes(vec![layer(LayerOp::Content(
            overlay,
            Some(ContentOp::Replace(solid(0.0, 1.0, 0.0, 10.0, 10.0))),
        ))]))
        .unwrap();
    encoder.frame(now, 2.0).unwrap();
    let after_overlay = encoder.take_log();
    assert!(
        !after_overlay
            .iter()
            .any(|line| line.starts_with(&format!("Record node={capture_node} "))),
        "overlay change must not re-record capture node: {after_overlay:?}"
    );

    // Clearing both cards and dropping the group emits ReleaseNode before ReleaseEffect.
    encoder
        .commit(changes(vec![
            layer(LayerOp::Backdrop(card_a, None)),
            layer(LayerOp::Backdrop(card_b, None)),
        ]))
        .unwrap();
    drop(group);
    encoder.frame(now, 2.0).unwrap();
    let released = encoder.take_log();
    let release_node_pos = released
        .iter()
        .position(|line| line == &format!("ReleaseNode node={capture_node}"))
        .unwrap_or_else(|| panic!("expected ReleaseNode for capture: {released:?}"));
    let release_effect_pos = released
        .iter()
        .position(|line| line.starts_with("ReleaseEffect "))
        .unwrap_or_else(|| panic!("expected ReleaseEffect for backdrop effect: {released:?}"));
    assert!(
        release_node_pos < release_effect_pos,
        "ReleaseNode must precede ReleaseEffect: {released:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "table of five explicit refusal scenarios for unsupported HWUI backdrop inputs"
)]
fn unsupported_backdrop_configurations_are_refused_honestly() {
    use crate::hwui::MaterialBackdropSpec;
    use cherenkov_record::{BackdropId, BackdropOuter, BackdropSample, Projective, Refraction};

    let spec = |anchor| MaterialBackdropSpec {
        curve: [0.9, 0.83, 0.925, 0.815],
        amount: 0.75,
        chroma: 0.375,
        offset: 0.1,
        sigma_pt: 29.5,
        capture_scale: 0.25,
        display_scale: 1.0,
        canvas: None,
        anchor,
    };

    // 1. Missing clip shape.
    {
        let mut encoder = Encoder::new().unwrap();
        let root = encoder.tree().root();
        let mat = LayerId::new(401);
        let group = encoder.backdrops().register(spec(None)).unwrap();
        encoder
            .commit(changes(vec![
                layer(LayerOp::Create(mat)),
                layer(LayerOp::Push {
                    parent: root,
                    child: mat,
                }),
                layer(LayerOp::Backdrop(
                    mat,
                    Some(Retarget {
                        target: BackdropSample::new(group.id()),
                        animation: None,
                        start: None,
                    }),
                )),
            ]))
            .unwrap();
        let err = encoder.frame(Instant::now(), 1.0).unwrap_err();
        assert!(
            matches!(err, HwuiError::Unsupported { layer: 401, .. })
                && err.to_string().contains("clip"),
            "{err}"
        );
    }

    // 2. Per-member backdrop effect.
    {
        let mut encoder = Encoder::new().unwrap();
        let root = encoder.tree().root();
        let mat = LayerId::new(402);
        let group = encoder.backdrops().register(spec(None)).unwrap();
        let refraction = Refraction {
            depth: 10.0,
            strength: 20.0,
        };
        encoder
            .commit(changes(vec![
                layer(LayerOp::Create(mat)),
                layer(LayerOp::Push {
                    parent: root,
                    child: mat,
                }),
                layer(clip(mat, ShapeData::Rect(Rect::new(0.0, 0.0, 40.0, 40.0)))),
                layer(LayerOp::Backdrop(
                    mat,
                    Some(Retarget {
                        target: BackdropSample::with_effect(group.id(), refraction),
                        animation: None,
                        start: None,
                    }),
                )),
            ]))
            .unwrap();
        let err = encoder.frame(Instant::now(), 1.0).unwrap_err();
        assert!(
            matches!(err, HwuiError::Unsupported { layer: 402, .. }),
            "{err}"
        );
    }

    // 3. Non-zero outer extent.
    {
        let mut encoder = Encoder::new().unwrap();
        let root = encoder.tree().root();
        let mat = LayerId::new(403);
        let group = encoder.backdrops().register(spec(None)).unwrap();
        encoder
            .commit(changes(vec![
                layer(LayerOp::Create(mat)),
                layer(LayerOp::Push {
                    parent: root,
                    child: mat,
                }),
                layer(clip(mat, ShapeData::Rect(Rect::new(0.0, 0.0, 40.0, 40.0)))),
                layer(LayerOp::Backdrop(
                    mat,
                    Some(Retarget {
                        target: BackdropSample::new(group.id())
                            .outer(BackdropOuter::new(8.0).unwrap()),
                        animation: None,
                        start: None,
                    }),
                )),
            ]))
            .unwrap();
        let err = encoder.frame(Instant::now(), 1.0).unwrap_err();
        assert!(
            matches!(err, HwuiError::Unsupported { layer: 403, .. }),
            "{err}"
        );
    }

    // 4. Unregistered backdrop id.
    {
        let mut encoder = Encoder::new().unwrap();
        let root = encoder.tree().root();
        let mat = LayerId::new(404);
        encoder
            .commit(changes(vec![
                layer(LayerOp::Create(mat)),
                layer(LayerOp::Push {
                    parent: root,
                    child: mat,
                }),
                layer(clip(mat, ShapeData::Rect(Rect::new(0.0, 0.0, 40.0, 40.0)))),
                layer(LayerOp::Backdrop(
                    mat,
                    Some(Retarget {
                        target: BackdropSample::new(BackdropId::new(999)),
                        animation: None,
                        start: None,
                    }),
                )),
            ]))
            .unwrap();
        let err = encoder.frame(Instant::now(), 1.0).unwrap_err();
        assert!(
            matches!(
                err,
                HwuiError::Unregistered {
                    layer: 404,
                    kind: "backdrop",
                    id: 999
                }
            ),
            "{err}"
        );
    }

    // 5. Projective (3D perspective) transform on material member.
    {
        let mut encoder = Encoder::new().unwrap();
        let root = encoder.tree().root();
        let mat = LayerId::new(405);
        let group = encoder.backdrops().register(spec(None)).unwrap();
        let perspective = Projective::perspective(400.0).unwrap();
        encoder
            .commit(changes(vec![
                layer(LayerOp::Create(mat)),
                layer(LayerOp::Push {
                    parent: root,
                    child: mat,
                }),
                layer(LayerOp::Projection(mat, perspective)),
                layer(LayerOp::Tilt(mat, prop(Vec2::new(0.4, 0.0)))),
                layer(clip(mat, ShapeData::Rect(Rect::new(0.0, 0.0, 40.0, 40.0)))),
                layer(LayerOp::Backdrop(
                    mat,
                    Some(Retarget {
                        target: BackdropSample::new(group.id()),
                        animation: None,
                        start: None,
                    }),
                )),
            ]))
            .unwrap();
        let err = encoder.frame(Instant::now(), 1.0).unwrap_err();
        assert!(
            matches!(err, HwuiError::Unsupported { layer: 405, .. })
                && err.to_string().contains("projective"),
            "{err}"
        );
    }
}

#[test]
fn spine_ancestor_with_opacity_isolates_backdrop_prefix() {
    use crate::hwui::MaterialBackdropSpec;
    use cherenkov_record::BackdropSample;

    let mut encoder = Encoder::new().unwrap();
    let root = encoder.tree().root();
    let container = LayerId::new(501);
    let inner_bg = LayerId::new(502);
    let mat = LayerId::new(503);

    let group = encoder
        .backdrops()
        .register(MaterialBackdropSpec {
            curve: [0.9, 0.83, 0.925, 0.815],
            amount: 0.75,
            chroma: 0.375,
            offset: 0.1,
            sigma_pt: 22.5,
            capture_scale: 0.25,
            display_scale: 1.0,
            canvas: None,
            anchor: None,
        })
        .unwrap();

    encoder
        .commit(changes(vec![
            layer(LayerOp::Create(container)),
            layer(LayerOp::Push {
                parent: root,
                child: container,
            }),
            layer(LayerOp::Opacity(container, prop(0.5))),
            layer(LayerOp::Create(inner_bg)),
            layer(LayerOp::Push {
                parent: container,
                child: inner_bg,
            }),
            layer(LayerOp::Content(
                inner_bg,
                Some(ContentOp::Replace(plain_picture())),
            )),
            layer(LayerOp::Create(mat)),
            layer(LayerOp::Push {
                parent: container,
                child: mat,
            }),
            layer(clip(mat, ShapeData::Rect(Rect::new(0.0, 0.0, 20.0, 20.0)))),
            layer(LayerOp::Backdrop(
                mat,
                Some(Retarget {
                    target: BackdropSample::new(group.id()),
                    animation: None,
                    start: None,
                }),
            )),
        ]))
        .unwrap();

    encoder.frame(Instant::now(), 1.0).unwrap();
    let log = encoder.take_log();

    // Isolated helper node for `container`'s opacity prefix carries `alpha=0.5`.
    assert!(
        log.iter()
            .filter(|line| {
                line.starts_with("SetAlpha ")
                    && line.contains(&format!("alpha={:08x}", 0.5_f32.to_bits()))
            })
            .count()
            >= 2,
        "both container and its backdrop isolation helper should set alpha=0.5: {log:?}"
    );
    // Record / EndRecord must balance.
    let records = log.iter().filter(|l| l.starts_with("Record ")).count();
    let ends = log.iter().filter(|l| *l == "EndRecord").count();
    assert_eq!(records, ends, "{log:?}");
}

#[test]
fn window_material_samples_window_clear_color_on_hwui() {
    use crate::renderer::material::WithinWindowLevel;
    use crate::renderer::mount::{MaterialRequest, Mount, hwui::HwuiHost};
    use waterui_controls::theme::ColorScheme;

    let mut surface = HwuiSurface::new(SurfaceId::new(11), || {}).unwrap();
    let registry = std::rc::Rc::new(cherenkov_record::MaterialRegistry::default());
    let backend = std::rc::Rc::new(crate::hwui::HwuiResources::new(
        Box::new(crate::hwui::platform::tests::Fake::default()),
        surface.encoder().registry().clone(),
        surface.encoder().effects().clone(),
        surface.encoder().backdrops().clone(),
    ));
    let host = HwuiHost::new(
        backend,
        std::rc::Rc::clone(&registry),
        std::sync::Arc::new(|| {}),
    );
    let mut mount = Mount::<HwuiTarget, crate::text::ParleyEngine>::new(
        std::rc::Rc::clone(surface.shared()),
        &registry,
    );

    let content = crate::renderer::mount::NodeCore::<crate::text::ParleyEngine>::detached();
    let mut content_prog =
        crate::renderer::mount::ProgramBuilder::new(std::rc::Rc::clone(&content.cell));
    content_prog.run().fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        &peniko::Brush::Solid(peniko::Color::from_rgb8(255, 0, 0)),
        None,
        &kurbo::Rect::new(0.0, 0.0, 40.0, 40.0),
    );
    content.retained.stage(content_prog.finish());

    surface
        .shared()
        .borrow_mut()
        .set_clear(color(0.95, 0.95, 0.95, 1.0));
    let window_material = MaterialRequest {
        scope: None,
        level: WithinWindowLevel::Regular,
        scheme: ColorScheme::Light,
        bounds: Rect::new(0.0, 0.0, 160.0, 120.0),
        visible: true,
    };
    let mut wakes = |_cell: &std::rc::Rc<
        crate::renderer::mount::NodeCell<crate::text::ParleyEngine>,
    >| { unreachable!("no mounted root carries a producer") };
    let mut scene_frames = crate::renderer::mount::SceneFrames::default();
    mount.commit(
        &host,
        Affine::IDENTITY,
        2.0,
        std::slice::from_ref(&content.cell),
        crate::renderer::mount::CommitReports {
            wakes: &mut wakes,
            scene_frames: &mut scene_frames,
        },
        Some(&window_material),
    );

    surface.frame(Instant::now(), 2.0).unwrap();
    let log = surface.take_log();
    let capture_node: u32 = log
        .iter()
        .find(|line| line.starts_with("SetEffect ") && !line.contains("effect=4294967295"))
        .expect("window material created a filtered capture node")
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("node="))
        .unwrap()
        .parse()
        .unwrap();
    let cap_start = log
        .iter()
        .position(|line| line.starts_with(&format!("Record node={capture_node} ")))
        .expect("capture node was recorded");
    let cap_end = cap_start
        + log[cap_start..]
            .iter()
            .position(|line| line == "EndRecord")
            .unwrap();
    let cap_ops = &log[cap_start..=cap_end];
    assert!(
        cap_ops.iter().any(|line| line.starts_with("Fill ")),
        "window material capture should fill with window clear colour: {cap_ops:?}"
    );
    assert!(
        log.iter()
            .any(|line| line == &format!("DrawNode node={capture_node}")),
        "window layer should draw capture node underneath content: {log:?}"
    );
}
