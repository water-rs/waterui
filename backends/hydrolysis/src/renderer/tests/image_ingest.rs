//! water-rs/hydrolysis#164 — a `peniko::ImageData` whose `data` length does
//! not match `width * height * bytes_per_pixel(format)` (the issue's example:
//! a grayscale buffer labelled `Rgba8`) used to reach wgpu
//! `Queue::write_texture` untouched and panic there with a message naming
//! neither the image nor the view; the unwind then panicked again in the
//! swapchain destructor and aborted the process. Validation now happens at
//! the first owned point on each ingest path: `check_well_formed_image`
//! refuses the peniko payloads `Recording::image` lowers, and
//! `ImageSource::new` (via `cherenkov::ImageData::new`) refuses malformed
//! buffers before a `Canvas` can register them.

use std::cell::RefCell;
use std::sync::Arc;

use peniko::{Blob, ImageAlphaType, ImageData, ImageFormat};
use waterui::{AnyView, View};
use waterui_core::handler::AnyViewBuilder;
use waterui_core::layout::{Rect, Size};
use waterui_graphics::canvas::{Canvas, ImageSource, PixelBuffer, PixelFormat};

use super::{MinimalTestTheme, test_environment};
use crate::HeadlessRuntime;
use crate::renderer::check_well_formed_image;

const WINDOW: u32 = 160;

/// A 10x10 `Rgba8` frame needs 400 bytes; the issue's malformed case ships
/// only the grayscale plane (100 bytes) under the `Rgba8` label.
fn malformed_image() -> ImageData {
    ImageData {
        data: Blob::from(vec![0u8; 100]),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: 10,
        height: 10,
    }
}

fn well_formed_image() -> ImageData {
    ImageData {
        data: Blob::from(vec![0u8; 400]),
        ..malformed_image()
    }
}

#[test]
fn malformed_image_data_is_refused_at_ingest() {
    let error = check_well_formed_image(&malformed_image())
        .expect_err("a malformed blob is refused, never uploaded");
    assert!(
        error.to_string().contains(
            "Rgba8 at 10x10 needs width*height*bytes_per_pixel = 400 bytes, but the blob holds 100 bytes"
        ),
        "{error}"
    );
}

#[test]
fn well_formed_image_data_passes_ingest() {
    check_well_formed_image(&well_formed_image()).expect("a well-formed image passes");
}

fn runtime_with(view: impl View) -> HeadlessRuntime {
    let view = RefCell::new(Some(AnyView::new(view)));
    let builder = AnyViewBuilder::<AnyView>::new(move || {
        view.borrow_mut()
            .take()
            .expect("the test view is built once")
    });
    HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        WINDOW,
        WINDOW,
        MinimalTestTheme::default(),
    )
}

#[test]
fn canvas_image_source_rejects_malformed_rgba8_buffer() {
    let err = ImageSource::new(PixelBuffer::new(
        10,
        10,
        PixelFormat::Rgba8,
        Arc::<[u8]>::from(vec![0u8; 100]),
    ))
    .expect_err("a malformed Rgba8 buffer is refused at ImageSource construction");
    assert!(
        err.to_string()
            .contains("10x10 Rgba8 needs 400 bytes, got 100"),
        "{err}"
    );
}

#[test]
fn canvas_accepts_a_well_formed_image() {
    let image = ImageSource::new(PixelBuffer::new(
        10,
        10,
        PixelFormat::Rgba8,
        Arc::<[u8]>::from(vec![0u8; 400]),
    ))
    .expect("a well-formed Rgba8 image is accepted");
    let mut runtime = runtime_with(Canvas::new(move |cx| {
        cx.image(image, Rect::from_size(Size::new(10.0, 10.0)));
    }));
    let _ = runtime.pump(false);
}
