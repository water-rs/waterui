//! Theme contract for [`Pager`](waterui_layout::Pager) page indicators and snapping physics.

use waterui_animation::animation::Animation;
use waterui_core::Environment;
use waterui_graphics::color::{
    Color,
    token::{Accent, Border, SurfaceVariant},
};

/// Default inactive dot diameter in logical points.
const DEFAULT_DOT_SIZE: f32 = 8.0;
/// Default active dot width in logical points (subtle pill highlight).
const DEFAULT_ACTIVE_DOT_WIDTH: f32 = 16.0;
/// Default gap between adjacent indicator dots in logical points.
const DEFAULT_DOT_SPACING: f32 = 8.0;
/// Default inset from the bottom edge of the pager viewport in logical points.
const DEFAULT_BOTTOM_INSET: f32 = 12.0;
/// Default horizontal padding inside the indicator pill backdrop.
const DEFAULT_PADDING_X: f32 = 10.0;
/// Default vertical padding inside the indicator pill backdrop.
const DEFAULT_PADDING_Y: f32 = 6.0;
/// Default fraction of page width that commits a drag to the adjacent page.
const DEFAULT_SNAP_THRESHOLD: f32 = 0.35;
/// Default spring stiffness for page snapping.
const DEFAULT_SNAP_STIFFNESS: f32 = 300.0;
/// Default spring damping for page snapping (near critical damping: `2 * sqrt(300) ~= 34.6`).
const DEFAULT_SNAP_DAMPING: f32 = 32.0;

/// Layout and interaction metrics for a pager's indicator and snap behavior.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PagerIndicatorMetrics {
    dot_size: f32,
    active_dot_width: f32,
    dot_spacing: f32,
    bottom_inset: f32,
    padding_x: f32,
    padding_y: f32,
    snap_threshold: f32,
}

impl PagerIndicatorMetrics {
    /// Creates pager indicator metrics with explicit geometry and snap threshold.
    #[must_use]
    pub const fn new(
        dot_size: f32,
        active_dot_width: f32,
        dot_spacing: f32,
        bottom_inset: f32,
        padding_x: f32,
        padding_y: f32,
        snap_threshold: f32,
    ) -> Self {
        Self {
            dot_size,
            active_dot_width,
            dot_spacing,
            bottom_inset,
            padding_x,
            padding_y,
            snap_threshold,
        }
    }

    /// Diameter of each inactive indicator dot in logical points.
    #[must_use]
    pub const fn dot_size(&self) -> f32 {
        self.dot_size
    }

    /// Width of the active indicator dot/pill in logical points.
    #[must_use]
    pub const fn active_dot_width(&self) -> f32 {
        self.active_dot_width
    }

    /// Horizontal spacing between indicator dots in logical points.
    #[must_use]
    pub const fn dot_spacing(&self) -> f32 {
        self.dot_spacing
    }

    /// Distance between the indicator container and the bottom edge of the pager.
    #[must_use]
    pub const fn bottom_inset(&self) -> f32 {
        self.bottom_inset
    }

    /// Horizontal padding inside the indicator backdrop capsule.
    #[must_use]
    pub const fn padding_x(&self) -> f32 {
        self.padding_x
    }

    /// Vertical padding inside the indicator backdrop capsule.
    #[must_use]
    pub const fn padding_y(&self) -> f32 {
        self.padding_y
    }

    /// Fraction of page width required for a stationary drag to commit to the next/previous page.
    #[must_use]
    pub const fn snap_threshold(&self) -> f32 {
        self.snap_threshold
    }
}

impl Default for PagerIndicatorMetrics {
    fn default() -> Self {
        Self::new(
            DEFAULT_DOT_SIZE,
            DEFAULT_ACTIVE_DOT_WIDTH,
            DEFAULT_DOT_SPACING,
            DEFAULT_BOTTOM_INSET,
            DEFAULT_PADDING_X,
            DEFAULT_PADDING_Y,
            DEFAULT_SNAP_THRESHOLD,
        )
    }
}

/// Visual and motion contract returned by [`WidgetTheme::pager_indicator`](super::WidgetTheme::pager_indicator).
#[derive(Debug, Clone)]
pub struct PagerIndicatorLook {
    metrics: PagerIndicatorMetrics,
    active_color: Color,
    inactive_color: Color,
    backdrop_color: Option<Color>,
    snap_animation: Animation,
}

impl PagerIndicatorLook {
    /// Creates a pager indicator look from metrics, semantic dot/backdrop colors, and snap motion.
    #[must_use]
    pub const fn new(
        metrics: PagerIndicatorMetrics,
        active_color: Color,
        inactive_color: Color,
        backdrop_color: Option<Color>,
        snap_animation: Animation,
    ) -> Self {
        Self {
            metrics,
            active_color,
            inactive_color,
            backdrop_color,
            snap_animation,
        }
    }

    /// Returns indicator layout and snap metrics.
    #[must_use]
    pub const fn metrics(&self) -> PagerIndicatorMetrics {
        self.metrics
    }

    /// Returns the color used to fill the active page indicator dot.
    #[must_use]
    pub const fn active_color(&self) -> &Color {
        &self.active_color
    }

    /// Returns the color used to fill inactive page indicator dots.
    #[must_use]
    pub const fn inactive_color(&self) -> &Color {
        &self.inactive_color
    }

    /// Returns the optional capsule backdrop color drawn behind the dots.
    #[must_use]
    pub const fn backdrop_color(&self) -> Option<&Color> {
        self.backdrop_color.as_ref()
    }

    /// Returns the snapping animation used when settling onto a target page.
    #[must_use]
    pub const fn snap_animation(&self) -> &Animation {
        &self.snap_animation
    }
}

/// Framework baseline pager indicator look derived from semantic theme tokens.
#[must_use]
pub fn default_pager_indicator_look(_env: &Environment) -> PagerIndicatorLook {
    PagerIndicatorLook::new(
        PagerIndicatorMetrics::default(),
        Color::new(Accent),
        Color::new(Border),
        Some(Color::new(SurfaceVariant)),
        Animation::spring(DEFAULT_SNAP_STIFFNESS, DEFAULT_SNAP_DAMPING),
    )
}
