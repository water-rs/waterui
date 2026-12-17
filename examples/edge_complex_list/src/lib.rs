//! Edge Complex List Example - 150,000 rows with variable heights, inline
//! images, badges, and mixed row layouts.
//!
//! Complements `examples/list` (uniform text rows) and `examples/edge_list`
//! (variable line counts) by exercising mixed image + badge + multi-line rows
//! inside one lazy list.

use waterui::app::{App, Windows};
use waterui::prelude::*;
use waterui::preview;
use waterui_image::{Image, reactive_image};

const ROW_COUNT: u64 = 150_000;

#[derive(Clone, Copy, Identifiable)]
struct Row {
    #[id]
    id: u64,
}

fn chip_color(index: u64) -> Color {
    match index % 4 {
        0 => Color::srgb_hex("#3B82F6"),
        1 => Color::srgb_hex("#10B981"),
        2 => Color::srgb_hex("#F59E0B"),
        _ => Color::srgb_hex("#EF4444"),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "thumbnail RGB channels are computed inside 0..=255"
)]
fn pattern_rgba(seed: u64, side: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (side * side * 4) as usize];
    let phase = ((seed * 37) % 128) as u8;
    for y in 0..side {
        for x in 0..side {
            let offset = ((y * side + x) * 4) as usize;
            let gx = ((x * 255) / side.max(1)) as u8;
            let gy = ((y * 255) / side.max(1)) as u8;
            pixels[offset] = gx.wrapping_add(phase);
            pixels[offset + 1] = gy;
            pixels[offset + 2] = 255u8.saturating_sub(gx / 2);
            pixels[offset + 3] = 255;
        }
    }
    pixels
}

fn thumbnail(seed: u64, side: u32) -> impl View {
    let (handle, image) = reactive_image();
    handle.set(Image::new(pattern_rgba(seed, side), side, side));
    let logical = f32::from(u16::try_from(side).expect("thumbnail fits u16"));
    image.resizable().size(logical, logical)
}

fn record_row(index: u64) -> impl View {
    let content = match index % 4 {
        0 => AnyView::new(
            hstack((
                thumbnail(index, 36),
                vstack((
                    text(text!("Asset #{index}")).subheadline(),
                    text("36x36 generated RGBA thumbnail").caption().muted(),
                ))
                .leading()
                .spacing(4.0),
            ))
            .spacing(10.0)
            .centered(),
        ),
        1 => AnyView::new(
            vstack((
                hstack((
                    text(text!("Release #{index}")).subheadline(),
                    spacer(),
                    text("BADGE")
                        .caption()
                        .padding_with(EdgeInsets::vertical(2.0).with_horizontal(6.0))
                        .background(Color::srgb_hex("#DBEAFE")),
                )),
                text("Second detail line for taller variable row height")
                    .caption()
                    .muted(),
                text("Third line exercises mixed content measurement")
                    .caption()
                    .muted(),
            ))
            .leading()
            .spacing(4.0),
        ),
        2 => AnyView::new(
            hstack((
                thumbnail(index, 28),
                vstack((
                    text(text!("Digest #{index}")).subheadline(),
                    text("28x28 image beside two summary lines")
                        .caption()
                        .muted(),
                    text("Mixed row variant #2").caption().muted(),
                ))
                .leading()
                .spacing(4.0),
                spacer(),
                text("MIX").caption().muted(),
            ))
            .spacing(10.0),
        ),
        _ => AnyView::new(
            hstack((
                Circle.fill(chip_color(index)).size(10.0, 10.0),
                text(text!("Metric #{index}")).subheadline(),
                spacer(),
                text("OK").caption().muted(),
            ))
            .spacing(8.0)
            .centered(),
        ),
    };

    content.padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0))
}

/// The edge-complex-list example page: variable heights, inline images, and mixed rows.
#[preview]
pub fn demo() -> impl View {
    let records = BindingList::from((0..ROW_COUNT).map(|id| Row { id }).collect::<Vec<_>>());
    let list = List::for_each(records, |row| record_row(row.id));

    vstack((
        vstack((
            text("150,000 mixed-content rows").title(),
            text("Rows mix generated RGBA images, badges, and 1-3 text lines.")
                .subheadline()
                .muted(),
        ))
        .leading()
        .padding(),
        Divider,
        list,
    ))
    .leading()
}

/// Builds the edge-complex-list example app.
pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("", demo))
}
