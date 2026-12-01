//! Client-side window titlebar contract.
//!
//! A desktop host draws client-side decorations only when the platform cannot
//! provide server-side decorations. The host owns the interaction machinery;
//! the style package owns the presentation through [`TitlebarLook`]. The look
//! is ordinary style data, so a style package may replace it without the host
//! knowing which package supplied it.

use nami::Signal as _;
use waterui_core::Environment;
use waterui_graphics::color::token::{Foreground, Surface, SurfaceVariant};
use waterui_graphics::color::{Color, WorkingColor};

/// The caption buttons a window supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitlebarButtons {
    /// Whether the window may be minimized.
    pub minimize: bool,
    /// Whether the window may be maximized or restored.
    pub maximize: bool,
    /// Whether the window may be closed.
    pub close: bool,
}

/// The state a host gives the titlebar presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitlebarSpec {
    /// The window title shown in the bar.
    pub title: String,
    /// Whether the window is focused.
    pub active: bool,
    /// Whether the window is currently maximized.
    pub maximized: bool,
    /// The caption buttons the window supports.
    pub buttons: TitlebarButtons,
}

/// Concrete titlebar colours after resolution in an environment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedTitlebarLook {
    /// The titlebar background.
    pub background: WorkingColor,
    /// Title and button foreground.
    pub foreground: WorkingColor,
    /// Ordinary button hover background.
    pub button_hover_background: WorkingColor,
    /// Close button hover background.
    pub close_hover_background: WorkingColor,
    /// Bar height in logical pixels.
    pub height: f32,
    /// Square caption button width in logical pixels.
    pub button_width: f32,
    /// Resize border thickness in logical pixels.
    pub border_width: f32,
}

/// The titlebar presentation supplied by a style package.
///
/// The default reads the `Surface`, `SurfaceVariant` and `Foreground` theme
/// tokens, so it follows the active environment and color scheme rather than
/// hard-coding a platform palette.
#[derive(Debug, Clone)]
pub struct TitlebarLook {
    /// The titlebar background.
    pub background: Color,
    /// Title and button foreground.
    pub foreground: Color,
    /// Ordinary button hover background.
    pub button_hover_background: Color,
    /// Close button hover background.
    pub close_hover_background: Color,
    /// Bar height in logical pixels.
    pub height: f32,
    /// Square caption button width in logical pixels.
    pub button_width: f32,
    /// Resize border thickness in logical pixels.
    pub border_width: f32,
}

impl Default for TitlebarLook {
    fn default() -> Self {
        Self {
            background: Color::new(Surface),
            foreground: Color::new(Foreground),
            button_hover_background: Color::new(SurfaceVariant),
            close_hover_background: Color::new(waterui_graphics::color::token::Error),
            height: 32.0,
            button_width: 46.0,
            border_width: 4.0,
        }
    }
}

impl TitlebarLook {
    /// Resolves the look's reactive colours in `env`.
    #[must_use]
    pub fn resolved(&self, env: &Environment) -> ResolvedTitlebarLook {
        ResolvedTitlebarLook {
            background: self.background.resolve(env).snapshot(),
            foreground: self.foreground.resolve(env).snapshot(),
            button_hover_background: self.button_hover_background.resolve(env).snapshot(),
            close_hover_background: self.close_hover_background.resolve(env).snapshot(),
            height: self.height,
            button_width: self.button_width,
            border_width: self.border_width,
        }
    }
}
