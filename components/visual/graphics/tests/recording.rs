//! The recording boundary's contract: constant and signal operands, engine
//! resource handles, and what a CPU offscreen renderer draws for `Drawing`
//! and `Canvas`.
#![cfg(feature = "cpu")]

use std::rc::Rc;
use std::sync::Arc;

use nami::{Binding, SignalExt};
use waterui_core::layout::{Rect, Size};
use waterui_graphics::backend::cherenkov_cpu::Raster;
use waterui_graphics::backend::draw::kurbo::Shape as _;
use waterui_graphics::backend::draw::{
    Color, Content, ContentChange, Draw, LayoutSize, Recorder, Srgb, Stroke, WorkingColor,
};
use waterui_graphics::backend::{
    FontSource, ImageColorSpace, ImageData, RedrawHandle, Rgba8, invalidate_on_change,
};
use waterui_graphics::canvas::{
    Drawing, Font, Glyph, GlyphRun, ImageColorSpace as CanvasColorSpace, ImageSource, PixelBuffer,
    PixelFormat, Sampling,
};
use waterui_graphics::{OffscreenRenderer, OffscreenSize};

fn srgb(red: f32, green: f32, blue: f32) -> WorkingColor {
    Color::<Srgb>::new([red, green, blue, 1.0]).into()
}

fn filled_square(recorder: &mut Recorder, color: WorkingColor) {
    recorder.fill(
        waterui_graphics::backend::draw::kurbo::Rect::new(0.0, 0.0, 4.0, 4.0).to_path(0.05),
        color,
    );
}

#[test]
fn a_fill_is_one_command_in_the_recorded_content() {
    let content = Content::record(&LayoutSize::new(), |recorder| {
        filled_square(recorder, srgb(1.0, 0.0, 0.0));
        recorder.stroke(
            waterui_graphics::backend::draw::kurbo::Rect::new(0.0, 0.0, 4.0, 4.0).to_path(0.05),
            Stroke::new(1.0),
            srgb(0.0, 0.0, 1.0),
        );
    });
    assert_eq!(content.len(), 2);
}

#[test]
fn a_clip_scopes_the_commands_inside_it() {
    let drawing = Drawing::record(Size::new(8.0, 8.0), |cx| {
        cx.clip(Rect::from_size(Size::new(4.0, 8.0)), |cx| {
            cx.fill(Rect::from_size(Size::new(8.0, 8.0)), srgb(1.0, 0.0, 0.0));
        });
    });
    let size = OffscreenSize::try_from_pixels(8, 8).expect("non-zero");
    let bitmap = OffscreenRenderer::<Raster>::cpu()
        .expect("engine failed to start")
        .render_drawing(&drawing, size)
        .expect("rasterise failed");
    let left = bitmap.pixel(1, 4);
    let right = bitmap.pixel(7, 4);
    assert!(left[0] > 250, "clipped-in pixel should be red: {left:?}");
    assert_eq!(
        right,
        [0, 0, 0, 0],
        "the clip let its body leak right of x=4"
    );
}

fn tiny_image() -> ImageData<Rgba8> {
    let bytes = [255, 0, 0, 255, 0, 0, 255, 255];
    ImageData::<Rgba8>::new(2, 1, Vec::from(bytes))
        .expect("valid image")
        .color_space(ImageColorSpace::Srgb)
        .premultiplied()
}

#[test]
fn image_data_rejects_zero_size_and_byte_length_mismatch() {
    assert!(ImageData::<Rgba8>::new(0, 1, Vec::from([0u8; 4])).is_err());
    assert!(ImageData::<Rgba8>::new(1, 0, Vec::from([0u8; 4])).is_err());
    assert!(ImageData::<Rgba8>::new(2, 1, Vec::from([0u8; 4])).is_err());
    assert!(ImageData::<Rgba8>::new(2, 1, Vec::from([0u8; 12])).is_err());
}

#[test]
fn an_image_draws_where_the_recording_put_it() {
    let bytes = Arc::<[u8]>::from([255, 0, 0, 255, 0, 0, 255, 255]);
    let mut buffer = PixelBuffer::new(2, 1, PixelFormat::Rgba8, bytes);
    buffer.color_space = CanvasColorSpace::Srgb;
    buffer.premultiplied = true;
    let source = ImageSource::new(buffer).expect("image source");
    let drawing = Drawing::record(Size::new(8.0, 8.0), move |cx| {
        cx.image_sampled(
            &source,
            Rect::from_size(Size::new(8.0, 8.0)),
            Sampling::Nearest,
        );
    });
    let size = OffscreenSize::try_from_pixels(8, 8).expect("non-zero");
    let bitmap = OffscreenRenderer::<Raster>::cpu()
        .expect("engine failed to start")
        .render_drawing(&drawing, size)
        .expect("rasterise failed");
    let left = bitmap.pixel(2, 4);
    let right = bitmap.pixel(6, 4);
    assert!(left[0] > 200 && left[2] < 40, "left texel: {left:?}");
    assert!(right[2] > 200 && right[0] < 40, "right texel: {right:?}");
}

fn installed_font_bytes(family_name: &str) -> Arc<[u8]> {
    let mut collection = fontique::Collection::new(fontique::CollectionOptions::default());
    let family = collection.family_by_name(family_name).unwrap_or_else(|| {
        panic!(
            "font family `{family_name}` is not installed; install the test fonts \
             with `uv run backends/hydrolysis/test-fonts/install.py`"
        )
    });
    let font = family
        .default_font()
        .expect("the resolved family carries no default face");
    Arc::from(
        font.load(None)
            .expect("the resolved face failed to load")
            .as_ref(),
    )
}

#[test]
fn a_glyph_run_draws_its_glyphs() {
    let source = installed_font_bytes("Roboto");
    let face = ttf_parser::Face::parse(source.as_ref(), 0).expect("test font did not parse");
    let glyph = face.glyph_index('A').expect("the test font has no 'A'").0;
    let font = Font::from_bytes(source, 0);
    let drawing = Drawing::record(Size::new(32.0, 32.0), move |cx| {
        cx.glyphs(
            &GlyphRun::new(
                font.clone(),
                28.0,
                Arc::from([Glyph {
                    id: u32::from(glyph),
                    x: 4.0,
                    y: 28.0,
                }]),
            ),
            srgb(1.0, 1.0, 1.0),
        );
    });
    let size = OffscreenSize::try_from_pixels(32, 32).expect("non-zero");
    let bitmap = OffscreenRenderer::<Raster>::cpu()
        .expect("engine failed to start")
        .render_drawing(&drawing, size)
        .expect("rasterise failed");
    assert!(
        bitmap.rgba8().as_chunks::<4>().0.iter().any(|px| px[3] > 0),
        "the glyph run produced no ink"
    );
}

#[test]
fn a_held_source_registers_once_and_a_released_one_registers_fresh() {
    let font_bytes = installed_font_bytes("Roboto");

    let engine = Rc::new(
        waterui_graphics::backend::cherenkov::Engine::<Raster>::new(
            waterui_graphics::backend::cherenkov_cpu::RasterConfig::default(),
        )
        .expect("raster engine"),
    );
    let resources = waterui_graphics::backend::SceneResources::new(engine);
    let (first_id, image_id) = {
        let first = resources
            .font(FontSource::bytes(Arc::clone(&font_bytes)))
            .expect("font registration failed");
        let second = resources
            .font(FontSource::bytes(Arc::<[u8]>::from(&font_bytes[..])))
            .expect("font registration failed");
        assert_eq!(
            first, second,
            "the same font source must mint one engine registration while it is held"
        );

        let image_a = resources
            .image(tiny_image())
            .expect("image registration failed");
        let image_b = resources
            .image(tiny_image())
            .expect("image registration failed");
        assert_eq!(image_a, image_b);
        let mut names = resources.recording();
        (
            names.name(&first).expect("registered on this target"),
            names.name(&image_a).expect("registered on this target"),
        )
    };

    let third = resources
        .font(FontSource::bytes(Arc::clone(&font_bytes)))
        .expect("font registration failed");
    let image_c = resources
        .image(tiny_image())
        .expect("image registration failed");
    let mut names = resources.recording();
    assert_ne!(
        first_id,
        names.name(&third).expect("registered on this target"),
        "a released registration must not come back"
    );
    assert_ne!(
        image_id,
        names.name(&image_c).expect("registered on this target")
    );
}

#[test]
fn a_signal_operand_updates_the_content_without_recording_again() {
    let color = Binding::container(srgb(1.0, 0.0, 0.0));
    let paint = color.computed();
    let mut content = Content::record(&LayoutSize::new(), |recorder| {
        recorder.fill(
            waterui_graphics::backend::draw::kurbo::Rect::new(0.0, 0.0, 4.0, 4.0).to_path(0.05),
            paint,
        );
    });

    let Some(ContentChange::Replace(_)) = content.take_change() else {
        panic!("a finished recording reports its initial replacement");
    };
    color.set(srgb(0.0, 1.0, 0.0));
    let Some(ContentChange::Update(_)) = content.take_change() else {
        panic!("a bound operand must report an incremental update, not a re-record");
    };
    assert_eq!(
        content.take_change(),
        None,
        "nothing changed after the set was consumed"
    );
}

#[test]
fn an_invalidator_fires_when_a_bound_signal_changes() {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked = Arc::clone(&flag);
    let invalidator =
        RedrawHandle::new(move || asked.store(true, std::sync::atomic::Ordering::Relaxed));

    let color = Binding::container(srgb(1.0, 0.0, 0.0));
    let _guard = invalidate_on_change(&invalidator, &color.computed());
    color.set(srgb(0.0, 0.0, 1.0));
    assert!(
        flag.load(std::sync::atomic::Ordering::Relaxed),
        "a signal change did not reach the scene invalidator"
    );
}
