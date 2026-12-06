//! Leaf primitives: text, labels, colours, spacers, dividers and shapes.

use waterui::prelude::*;
use waterui::preview;

#[preview(component = waterui::catalog::text, variant = "multilingual")]
fn text_multilingual() -> impl View {
    vstack((
        text("The quick brown fox jumps over the lazy dog"),
        text("敏捷的棕色狐狸跳过了懒狗"),
        text("素早い茶色の狐がのろまな犬を飛び越える"),
        text("빠른 갈색 여우가 게으른 개를 뛰어넘는다"),
    ))
    .padding()
}

#[preview(component = waterui::catalog::text, variant = "styles")]
fn text_styles() -> impl View {
    vstack((
        text("Large title").title(),
        text("Headline").headline(),
        text("Body text"),
        text("Caption").caption(),
    ))
    .padding()
}

#[preview(component = waterui::catalog::color, variant = "swatches")]
fn color_swatches() -> impl View {
    hstack((
        Color::srgb(220, 38, 38).size(48.0, 48.0),
        Color::srgb(22, 163, 74).size(48.0, 48.0),
        Color::srgb(37, 99, 235).size(48.0, 48.0),
    ))
    .padding()
}

#[preview(component = waterui::catalog::spacer, variant = "between")]
fn spacer_between() -> impl View {
    hstack((text("Leading"), spacer(), text("Trailing"))).padding()
}

#[preview(component = waterui::catalog::divider, variant = "horizontal")]
fn divider_horizontal() -> impl View {
    vstack((text("Above"), Divider, text("Below"))).padding()
}

#[preview(component = waterui::catalog::shape, variant = "basic")]
fn shape_basic() -> impl View {
    hstack((
        Circle.fill(Color::srgb(37, 99, 235)).size(48.0, 48.0),
        RoundedRectangle::new(12.0)
            .fill(Color::srgb(22, 163, 74))
            .size(64.0, 48.0),
    ))
    .padding()
}
