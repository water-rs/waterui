//! Hydrolysis preview runtime for {{ ctx.app_display_name }}.

use crate::preview_symbol;
use waterui_preview_protocol::run::{PreviewColorScheme, PreviewRunConfig};

pub(crate) fn run() {
    // `app(env)` runs inside `app_environment` below; the subscriber must be
    // installed first or events the application emits while building its
    // `App` are dropped (water-rs/waterui#2513).
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    hydrolysis::init_tracing();
    let config = PreviewRunConfig::load_from_env()
        .unwrap_or_else(|error| panic!("hydrolysis preview: {error}"));
    let color_scheme = config.color_scheme().map(|scheme| match scheme {
        PreviewColorScheme::Light => waterui::theme::ColorScheme::Light,
        PreviewColorScheme::Dark => waterui::theme::ColorScheme::Dark,
    });
    // The environment is the application's own composition root: `app(env)`
    // installs the options and hooks the application configures, and the
    // preview style is constructed alongside exactly as `main` hands its style
    // to `hydrolysis::run`.
    let mut env = preview_symbol::app_environment(color_scheme);
    if let Some(scheme) = color_scheme {
        waterui::theme::install_color_scheme(&mut env, waterui::Computed::constant(scheme));
    }
    hydrolysis::preview::run(
        env,
        preview_symbol::preview_style(color_scheme),
        preview_symbol::load_preview_view,
        &config,
    )
    .unwrap_or_else(|error| match std::error::Error::source(&error) {
        Some(source) => panic!("hydrolysis preview: {error}: {source}"),
        None => panic!("hydrolysis preview: {error}"),
    });
}
