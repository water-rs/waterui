//! Hydrolysis preview test runtime for {{ ctx.app_display_name }}.

use std::io::Write as _;

use crate::preview_test;
use waterui_preview_protocol::run::{PreviewColorScheme, PreviewRunConfig};

pub(crate) fn run() {
    // `app(env)` runs inside `app_environment` below; the subscriber must be
    // installed first or events the application emits while building its
    // `App` are dropped (water-rs/waterui#2513).
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    hydrolysis::init_tracing();
    let config = PreviewRunConfig::load_from_env()
        .unwrap_or_else(|error| panic!("hydrolysis preview test: {error}"));
    let color_scheme = config.color_scheme().map(|scheme| match scheme {
        PreviewColorScheme::Light => waterui::theme::ColorScheme::Light,
        PreviewColorScheme::Dark => waterui::theme::ColorScheme::Dark,
    });
    let mut env = preview_test::app_environment(color_scheme);
    if let Some(scheme) = color_scheme {
        waterui::theme::install_color_scheme(&mut env, waterui::Computed::constant(scheme));
    }
    env.insert(hydrolysis::DeclaredFonts::default());
    hydrolysis::preview::run_session(
        env,
        preview_test::preview_style(color_scheme),
        preview_test::load_preview_view,
        &config,
        |session, config| {
            waterui_testing::preview::drive_semantic(
                session,
                config,
                preview_test::run_semantic_automation,
            )
        },
    )
    .unwrap_or_else(|error| match std::error::Error::source(&error) {
        Some(source) => panic!("hydrolysis preview test: {error}: {source}"),
        None => panic!("hydrolysis preview test: {error}"),
    });
    write_status("semantic ok");
}

fn write_status(message: &str) {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(message.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .unwrap_or_else(|error| panic!("hydrolysis preview test: failed to write status: {error}"));
}
