//! Generated {{ backend_label }} preview entry for `{{ crate_name_ident }}`.

#[cfg(feature = "dev")]
use waterui_dylib as _;

mod preview_target;
{% if let Some(preamble) = preamble %}
{{ preamble }}
{% endif %}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let resources = waterui::ResourceContext::new(
        concat!(env!("CARGO_MANIFEST_DIR"), "/resources/waterui_assets"),
        concat!(env!("CARGO_MANIFEST_DIR"), "/resources/fonts"),
    );
    let config = waterui_preview_protocol::run::PreviewRunConfig::load_from_env()
        .expect("the CLI writes the run configuration before exec");
    let compose = |env| {
        {% if has_app %}
        {{ crate_name_ident }}::app(waterui::configure_environment!(env))
            .into_parts()
            .into_env()
        {% else %}
        waterui::configure_environment!(env)
        {% endif %}
    };
{% if let Some(session_entry) = semantic_session_entry %}
    {{ session_entry }}(
        compose,
        preview_target::load_preview_view,
        resources,
        config,
        |session, config| {
            waterui_testing::preview::drive_semantic(
                session,
                &config,
                preview_target::run_semantic_automation,
            )
        },
    )?;
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(b"semantic ok\n")?;
{% else %}
    {{ entry }}(
        compose,
        preview_target::load_preview_view,
        resources,
        config,
    )?;
{% endif %}
    Ok(())
}
