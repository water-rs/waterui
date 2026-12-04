//! Hydrolysis MCP runtime for {{ ctx.app_display_name }}.

use waterui_mcp::ServerInfo;
use waterui_preview_protocol::hydrolysis::{MCP_RUN_CONFIG_ENV, McpRunConfig};
use waterui_testing::ui;

/// Mounts the app headless and serves it to an agent over MCP stdio.
pub(crate) fn run() {
    // `app(env)` runs inside the `serve_stdio` closure; the subscriber must
    // be installed first or events the application emits while building its
    // `App` are dropped (water-rs/waterui#2513).
    #[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
    hydrolysis::init_tracing();
    let config =
        crate::run_config::load_run_config::<McpRunConfig>(MCP_RUN_CONFIG_ENV, "mcp");
    waterui_mcp::serve_stdio(
        || {
            let mut builder_env = waterui::configure_environment!(waterui::env::Environment::new());
            // The CLI staged the graph's declared fonts into the resource directory.
            builder_env.insert(hydrolysis::DeclaredFonts::default());
            // Default style for the managed MCP runtime; an application can
            // supply its own via `hydrolysis::RuntimeStyle` in `app(env)`.
            {% if ctx.hydrolysis_theme_is_glass() %}
            let style = hydrolysis_glass::Glass::from_environment(&builder_env);
            {% else %}
            let style = hydrolysis_m3::Material3::defaults();
            {% endif %}
            ui()
                .environment(builder_env)
                .viewport(config.width(), config.height())
                .scale_factor(config.scale_factor())
                .theme(style)
                .mount_app(|env| {{ ctx.crate_name_ident() }}::app(env))
        },
        ServerInfo {
            name: "{{ ctx.app_display_name }}".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("hydrolysis mcp: server failed: {error}"));
}
