//! Theme look for draggable dividers in [`ResizableSplit`](waterui_layout::ResizableSplit).

use cherenkov_record::{Paint, WorkingColor};
use waterui_core::{Environment, Signal as _};
use waterui_graphics::color::{
    Color,
    token::{Accent, Border, MutedForeground, SurfaceVariant},
};
use waterui_layout::SplitDividerStyle;

/// Default visual width/height of a [`SplitDividerStyle::Thin`] divider in
/// logical points.
const THIN_DIVIDER_THICKNESS: f32 = 1.0;
/// Minimum pointer hit-target extent for a [`SplitDividerStyle::Thin`] divider
/// in logical points so a 1pt hairline stays easy to grab.
const THIN_DIVIDER_HIT_THICKNESS: f32 = 8.0;
/// Default visual width/height of a [`SplitDividerStyle::Thick`] divider in
/// logical points.
const THICK_DIVIDER_THICKNESS: f32 = 8.0;
/// Minimum pointer hit-target extent for a [`SplitDividerStyle::Thick`]
/// divider in logical points.
const THICK_DIVIDER_HIT_THICKNESS: f32 = 12.0;
/// Default centered grip pill thickness on a thick divider in logical points.
const THICK_GRIP_THICKNESS: f32 = 3.0;
/// Default centered grip pill length on a thick divider in logical points.
const THICK_GRIP_LENGTH: f32 = 28.0;

/// Visual metrics and fills for a [`ResizableSplit`](waterui_layout::ResizableSplit)
/// divider.
#[derive(Debug, Clone)]
pub struct SplitDividerLook {
    /// Visual thickness of the divider along the split axis in logical points.
    pub thickness: f32,
    /// Pointer hit-test thickness along the split axis in logical points.
    pub hit_thickness: f32,
    /// Fill painted across the divider track at rest.
    pub track_fill: Paint,
    /// Fill painted across the divider track while actively dragged.
    pub active_fill: Paint,
    /// Optional centered grip pill fill (drawn when `grip_length > 0.0`).
    pub grip_fill: Option<Paint>,
    /// Grip pill thickness perpendicular to the divider line in logical points.
    pub grip_thickness: f32,
    /// Grip pill length along the divider line in logical points.
    pub grip_length: f32,
}

fn resolve_token_paint(token: impl Into<Color>, env: &Environment, alpha_scale: f32) -> Paint {
    let resolved: WorkingColor = token.into().resolve(env).snapshot();
    let alpha = (resolved.components[3] * alpha_scale).clamp(0.0, 1.0);
    Paint::from(resolved.with_alpha(alpha))
}

/// Default semantic-token look for a [`ResizableSplit`](waterui_layout::ResizableSplit)
/// divider of `style`.
#[must_use]
pub fn default_split_divider_look(style: SplitDividerStyle, env: &Environment) -> SplitDividerLook {
    match style {
        SplitDividerStyle::Thick => SplitDividerLook {
            thickness: THICK_DIVIDER_THICKNESS,
            hit_thickness: THICK_DIVIDER_HIT_THICKNESS,
            track_fill: resolve_token_paint(SurfaceVariant, env, 1.0),
            active_fill: resolve_token_paint(Accent, env, 0.25),
            grip_fill: Some(resolve_token_paint(MutedForeground, env, 0.6)),
            grip_thickness: THICK_GRIP_THICKNESS,
            grip_length: THICK_GRIP_LENGTH,
        },
        _ => SplitDividerLook {
            thickness: THIN_DIVIDER_THICKNESS,
            hit_thickness: THIN_DIVIDER_HIT_THICKNESS,
            track_fill: resolve_token_paint(Border, env, 1.0),
            active_fill: resolve_token_paint(Accent, env, 1.0),
            grip_fill: None,
            grip_thickness: 0.0,
            grip_length: 0.0,
        },
    }
}
