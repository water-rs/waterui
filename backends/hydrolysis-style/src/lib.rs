//! Renderer-independent style and widget-theme contract for Hydrolysis.
//!
//! Style packages (such as `hydrolysis-m3` and `hydrolysis-glass`) depend on
//! this crate to implement [`Style`] and [`theme::WidgetTheme`] without
//! pulling in the Hydrolysis renderer, Cherenkov GPU/CPU painters, desktop
//! windowing hosts, or Android JNI host dependencies.

pub mod theme;

use std::fmt;
use std::rc::Rc;

use waterui_controls::theme::{SystemColorScheme, installed_system_color_scheme};
use waterui_core::Environment;
use waterui_core::plugin::Plugin;

/// A presentation style for the rendered Hydrolysis runtime: the type a style
/// package implements, and what `hydrolysis::run(app, env, style)` accepts.
///
/// A `Style` is the runtime's widget theme plus the package's token set:
/// the runtime assembles the environment's theme tokens with framework
/// defaults beneath [`Self::install_tokens`] beneath the application's own
/// environment ([`theme::install_theme_tokens`]), and finally owns the
/// style itself and hands `&dyn` [`WidgetTheme`] to the
/// layout and encode contexts. The [`theme`] module documents the whole
/// contract a style package targets.
///
/// The semantic runtime (`SemanticRuntime`) takes no `Style`: widget
/// structure, roles, labels, values, states and actions never depend on one.
/// A theme read during view build or patch is a compile error by
/// construction — build and patch contexts cannot reach a theme.
pub trait Style: theme::WidgetTheme + 'static {
    /// Installs the style package's colour, font and other environment
    /// tokens. The environment already carries the application's entries
    /// layered over the framework defaults, so an installed value can be
    /// read here (e.g. the application's colour scheme), and the
    /// application's own entries still win in the assembled environment.
    fn install_tokens(&self, env: &mut Environment);
}

/// A Hydrolysis runtime [`Style`] installed in the application's [`Environment`].
///
/// Applications that want to choose or configure their Hydrolysis design system
/// from Rust install this inside `app(mut env)` with
/// `env.install(RuntimeStyle::new(style))`. Installing through [`Plugin::install`]
/// applies [`Style::install_tokens`] immediately while preserving
/// [`SystemColorScheme`]; every Hydrolysis runner (desktop, mobile, web,
/// headless, and MCP) reads the installed [`RuntimeStyle`] from the environment
/// returned by `app(env)` instead of keeping the launcher's default style.
#[derive(Clone)]
pub struct RuntimeStyle {
    style: Rc<dyn Style>,
    tokens_installed: bool,
}

impl RuntimeStyle {
    /// Wraps `style` as an environment-installable runtime style.
    #[must_use]
    pub fn new(style: impl Style) -> Self {
        Self::from_rc(Rc::new(style))
    }

    /// Wraps a type-erased [`Style`] as an environment-installable runtime style.
    #[must_use]
    pub const fn from_rc(style: Rc<dyn Style>) -> Self {
        Self {
            style,
            tokens_installed: false,
        }
    }

    /// The underlying [`Style`] trait object.
    #[must_use]
    pub const fn style(&self) -> &Rc<dyn Style> {
        &self.style
    }

    /// Whether [`Plugin::install`] has already run [`Style::install_tokens`] for
    /// this installation.
    #[must_use]
    pub(crate) const fn tokens_installed(&self) -> bool {
        self.tokens_installed
    }

    #[must_use]
    pub(crate) fn mark_tokens_installed(&self) -> Self {
        Self {
            style: Rc::clone(&self.style),
            tokens_installed: true,
        }
    }
}

impl fmt::Debug for RuntimeStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeStyle")
            .field("tokens_installed", &self.tokens_installed)
            .finish_non_exhaustive()
    }
}

impl Plugin for RuntimeStyle {
    fn install(self, env: &mut Environment) {
        let system_scheme = installed_system_color_scheme(env);
        self.style.install_tokens(env);
        if let Some(system_scheme) = system_scheme {
            env.insert(SystemColorScheme::new(system_scheme));
        }
        env.insert(Self {
            style: self.style,
            tokens_installed: true,
        });
    }
}

/// The drawing vocabulary of the style contract: the `Recorder` a
/// [`WidgetTheme`] and its looks record into, `Paint`,
/// the shapes, the colour, material and animation types, and the `kurbo`
/// geometry the [`theme`] signatures name. A style package draws with these,
/// so it records with the same recorder the renderer consumes.
pub use cherenkov_record as draw;
pub use theme::*;
