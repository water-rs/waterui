//! Generated Apple in-process preview payload for `{{ crate_name_ident }}`.

#[cfg(feature = "dev")]
use waterui_dylib as _;
{% if let Some(runtime_ident) = apple_runtime_ident %}
#[cfg(target_vendor = "apple")]
use {{ runtime_ident }} as _;
{% endif %}

mod preview_target;

/// Composes the user application's environment across the preview payload
/// boundary.
///
/// # Safety
/// `env` must be a non-null pointer created by `Box::into_raw(Box::new(env))`
/// from the preview runner built in the same Cargo invocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn waterui_preview_compose_env(env: *mut ()) -> *mut () {
    // SAFETY: Caller transfers ownership of `Box<waterui::env::Environment>`.
    let env: Box<waterui::env::Environment> = unsafe { Box::from_raw(env.cast()) };
{% if has_app %}
    let composed = {{ crate_name_ident }}::app(waterui::configure_environment!(*env))
        .into_parts()
        .into_env();
{% else %}
    let composed = waterui::configure_environment!(*env);
{% endif %}
    Box::into_raw(Box::new(composed)).cast()
}

/// Loads the selected preview view and transfers ownership as a raw pointer to
/// `Box<waterui::AnyView>`.
#[unsafe(no_mangle)]
pub extern "C" fn waterui_preview_load_view() -> *mut () {
    let view = preview_target::load_preview_view();
    Box::into_raw(Box::new(view)).cast()
}
{% if semantic_test %}
{% if let Some(runtime_ident) = apple_runtime_ident %}

/// Runs the semantic preview automation block against the mounted Apple
/// offscreen session across the preview payload boundary.
///
/// # Safety
/// `app` must point to a live `waterui_testing::SemanticApp<waterui_apple::preview::PreviewSession>`
/// constructed by the preview runner built in the same Cargo invocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn waterui_preview_run_semantic(app: *mut ()) {
    // SAFETY: Caller passes a valid mutable reference to the shared session wrapper.
    let app: &mut waterui_testing::SemanticApp<
        {{ runtime_ident }}::waterui_apple::preview::PreviewSession,
    > = unsafe { &mut *app.cast() };
    preview_target::run_semantic_automation(app);
}
{% endif %}
{% endif %}
