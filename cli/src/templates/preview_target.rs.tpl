//! Generated {{ backend_label }} preview target for `{{ crate_name_ident }}`.

{% if expression_mode %}
pub(crate) fn load_preview_view() -> waterui::AnyView {
    use {{ crate_name_ident }}::*;
    use waterui::prelude::*;
    use waterui as waterui;
    use waterui::binding;

    let view = { {{ preview_expression }} };
    waterui::AnyView::new(view)
}
{% elif batch_mode %}
fn ensure_preview_crate_is_linked() {
    {% if has_app %}
    let _: fn(waterui::env::Environment) -> _ = {{ crate_name_ident }}::app;
    {% else %}
    use {{ crate_name_ident }} as _;
    {% endif %}
}

{% for item in batch_entries %}
unsafe extern "C" {
    #[link_name = "{{ item.symbol }}"]
    fn {{ item.extern_fn_name }}() -> *mut ();
}
{% endfor %}

pub(crate) fn load_preview_view() -> waterui::AnyView {
    ensure_preview_crate_is_linked();
    let symbol = std::env::var("WATERUI_PREVIEW_SYMBOL")
        .expect("WATERUI_PREVIEW_SYMBOL must be set for batch preview runs");
    let ptr = match symbol.as_str() {
        {% for item in batch_entries %}
        "{{ item.symbol }}" => unsafe { {{ item.extern_fn_name }}() },
        {% endfor %}
        other => panic!("unknown preview symbol `{other}`"),
    };
    let boxed: Box<waterui::AnyView> = unsafe { Box::from_raw(ptr.cast()) };
    *boxed
}
{% else %}
fn ensure_preview_crate_is_linked() {
    {% if has_app %}
    let _: fn(waterui::env::Environment) -> _ = {{ crate_name_ident }}::app;
    {% else %}
    use {{ crate_name_ident }} as _;
    {% endif %}
}

unsafe extern "C" {
    #[link_name = "{{ preview_symbol }}"]
    fn {{ extern_fn_name }}() -> *mut ();
}

pub(crate) fn load_preview_view() -> waterui::AnyView {
    ensure_preview_crate_is_linked();
    let ptr = unsafe { {{ extern_fn_name }}() };
    let boxed: Box<waterui::AnyView> = unsafe { Box::from_raw(ptr.cast()) };
    *boxed
}
{% endif %}
{% if let Some(style) = preview_theme_style %}
/// The style the preview runtimes are constructed with — the value `main`
/// hands to `hydrolysis::run(app, env, style)`.
pub(crate) fn preview_style(
    color_scheme: Option<waterui::theme::ColorScheme>,
) -> impl hydrolysis::Style {
    {{ style }}
}

/// The environment previews resolve under.
///
/// For applications this goes through the application's own composition root
/// (`app(env)`) so previews see the same realizations and options a run would.
/// For component libraries without `app(env)`, the assembled baseline
/// environment is returned directly.
pub(crate) fn app_environment(
    color_scheme: Option<waterui::theme::ColorScheme>,
) -> waterui::env::Environment {
    let style = preview_style(color_scheme);
    let appearance = color_scheme.unwrap_or(waterui::theme::ColorScheme::Light);
    let mut host_env = waterui::env::Environment::new();
    host_env.insert(waterui::ReduceMotion::default());
    let caller_env = waterui::configure_environment!(waterui::env::Environment::new());
    let mut env = hydrolysis::theme::assemble_app_environment(
        host_env,
        &caller_env,
        Some(&style),
        appearance,
    );
    if let Some(scheme) = color_scheme {
        waterui::theme::install_color_scheme(&mut env, waterui::Computed::constant(scheme));
    }
    {% if has_app %}
    {{ crate_name_ident }}::app(env).into_parts().into_env()
    {% else %}
    env
    {% endif %}
}
{% endif -%}
{% if let Some(body) = semantic_automation_body %}
pub(crate) fn run_semantic_automation<S: waterui_testing::OffscreenSession>(
    app: &mut waterui_testing::SemanticApp<S>,
) {
    use waterui::prelude::*;
    use waterui_testing::*;

    {{ body }}
}
{% endif %}