//! Rendering metadata: opacity, transforms, shadow, border and clipping.

use waterui::prelude::*;
use waterui::preview;

fn tile(label: &'static str) -> impl View {
    text(label)
        .padding()
        .background(Color::srgb(37, 99, 235))
        .foreground(Color::srgb(255, 255, 255))
}

/// The `opacity` case `half`.
#[preview(component = waterui::catalog::opacity, variant = "half")]
pub fn opacity_half() -> impl View {
    hstack((tile("100%"), tile("50%").opacity(0.5))).padding()
}

/// The `scale` case `enlarged`.
#[preview(component = waterui::catalog::scale, variant = "enlarged")]
pub fn scale_enlarged() -> impl View {
    tile("Scaled").scale(1.5).padding()
}

/// The `rotation` case `quarter`.
#[preview(component = waterui::catalog::rotation, variant = "quarter")]
pub fn rotation_quarter() -> impl View {
    tile("Rotated").rotation(Angle::degrees(15.0)).padding()
}

/// The `offset` case `shifted`.
#[preview(component = waterui::catalog::offset, variant = "shifted")]
pub fn offset_shifted() -> impl View {
    tile("Offset").offset(12.0, 8.0).padding()
}

/// The `shadow` case `drop`.
#[preview(component = waterui::catalog::shadow, variant = "drop")]
pub fn shadow_drop() -> impl View {
    tile("Shadow")
        .shadow(waterui::style::Shadow::new(6.0))
        .padding()
}

/// The `border` case `outline`.
#[preview(component = waterui::catalog::border, variant = "outline")]
pub fn border_outline() -> impl View {
    text("Bordered")
        .padding()
        .border(Color::srgb(37, 99, 235), 2.0)
        .padding()
}

/// The `clip_shape` case `circle`.
#[preview(component = waterui::catalog::clip_shape, variant = "circle")]
pub fn clip_shape_circle() -> impl View {
    Color::srgb(22, 163, 74)
        .size(64.0, 64.0)
        .clip(Circle)
        .padding()
}
