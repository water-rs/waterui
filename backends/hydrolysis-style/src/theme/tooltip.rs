//! The tooltip look of the theme contract: what a style package returns for
//! `.tooltip(...)` presentation ([`TooltipLook`]).

use core::time::Duration;

use waterui_animation::animation::Animation;
use waterui_core::Environment;
use waterui_graphics::color::Color;
use waterui_graphics::color::token::{Background, Foreground};
use waterui_layout::padding::EdgeInsets;
use waterui_text::font::{Caption, Font};

/// Visual tokens, geometry, and motion governing how Hydrolysis presents a
/// plain `.tooltip(...)` overlay.
#[derive(Debug, Clone)]
pub struct TooltipLook {
    /// Bubble fill colour.
    pub container_color: Color,
    /// Supporting text colour inside the bubble.
    pub text_color: Color,
    /// Supporting text font.
    pub font: Font,
    /// Inner content padding inside the bubble.
    pub padding: EdgeInsets,
    /// Minimum bubble width in logical points.
    pub min_width: f32,
    /// Maximum bubble width in logical points before wrapping.
    pub max_width: f32,
    /// Minimum bubble height in logical points.
    pub min_height: f32,
    /// Bubble corner radius in logical points.
    pub corner_radius: f32,
    /// Distance between the anchor edge and the bubble in logical points.
    pub anchor_gap: f32,
    /// Minimum margin kept inside the window edges when clamping.
    pub window_margin: f32,
    /// How long a long-press presentation stays open before dismissing.
    pub dismiss_duration: Duration,
    /// Scale-in / scale-out animation.
    pub animation: Animation,
}

/// Default framework tooltip look built from theme tokens, used when a style
/// package does not override [`WidgetTheme::tooltip`](super::WidgetTheme::tooltip).
#[must_use]
pub fn default_tooltip_look(_env: &Environment) -> TooltipLook {
    TooltipLook {
        container_color: Color::new(Foreground),
        text_color: Color::new(Background),
        font: Font::from(Caption),
        padding: EdgeInsets::new(4.0, 8.0, 4.0, 8.0),
        min_width: 28.0,
        max_width: 320.0,
        min_height: 24.0,
        corner_radius: 4.0,
        anchor_gap: 4.0,
        window_margin: 2.0,
        dismiss_duration: Duration::from_millis(1500),
        animation: Animation::bezier(Duration::from_millis(150), 0.0, 0.0, 0.0, 1.0),
    }
}
