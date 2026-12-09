//! Generated Apple in-process preview runner.

use std::ffi::{CStr, CString, c_char, c_int, c_void};

#[cfg(feature = "dev")]
use waterui_dylib as _;
{% if let Some(runtime_ident) = apple_runtime_ident %}
#[cfg(target_vendor = "apple")]
use {{ runtime_ident }} as _;
{% endif %}

{% if let Some(preamble) = preamble %}
{{ preamble }}
{% else %}
// Embeds the preview `Info.plist` on iOS Simulator (`UIDeviceFamily` 1 so
// `UIKit` runs under the iPhone idiom). Expands to nothing on macOS.
waterui_apple::preview_info_plist!();
{% endif %}

// Apple `<dlfcn.h>` constants: resolve all symbols eagerly and keep payload
// symbols local to the loaded image.
const RTLD_NOW: c_int = 0x2;
const RTLD_LOCAL: c_int = 0x4;

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

type ComposeEnvFn = unsafe extern "C" fn(*mut ()) -> *mut ();
type LoadViewFn = extern "C" fn() -> *mut ();
{% if semantic_session_entry.is_some() %}
type RunSemanticFn = unsafe extern "C" fn(*mut ());
{% endif %}

fn last_dlerror() -> String {
    // SAFETY: `dlerror` returns null or a valid NUL-terminated C string.
    let ptr = unsafe { dlerror() };
    if ptr.is_null() {
        "unknown dlopen/dlsym error".to_string()
    } else {
        // SAFETY: `dlerror` guarantees a NUL-terminated string when non-null.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

{% if semantic_session_entry.is_some() %}
fn load_payload_entry() -> (ComposeEnvFn, LoadViewFn, RunSemanticFn) {
{% else %}
fn load_payload_entry() -> (ComposeEnvFn, LoadViewFn) {
{% endif %}
    let payload_path = std::env::var_os("WATERUI_PREVIEW_PAYLOAD_LIB")
        .expect("WATERUI_PREVIEW_PAYLOAD_LIB must be set before launching the Apple preview runner");
    let c_path = CString::new(payload_path.as_encoded_bytes())
        .expect("WATERUI_PREVIEW_PAYLOAD_LIB must not contain interior NUL bytes");
    // SAFETY: `c_path` is a valid NUL-terminated path to the staged payload dylib.
    let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
    assert!(
        !handle.is_null(),
        "failed to load Apple preview payload {}: {}",
        std::path::Path::new(&payload_path).display(),
        last_dlerror()
    );

    // SAFETY: `handle` is a non-null handle returned by `dlopen`.
    let compose_ptr = unsafe { dlsym(handle, c"waterui_preview_compose_env".as_ptr()) };
    assert!(
        !compose_ptr.is_null(),
        "Apple preview payload is missing `waterui_preview_compose_env`: {}",
        last_dlerror()
    );
    // SAFETY: `handle` is a non-null handle returned by `dlopen`.
    let load_view_ptr = unsafe { dlsym(handle, c"waterui_preview_load_view".as_ptr()) };
    assert!(
        !load_view_ptr.is_null(),
        "Apple preview payload is missing `waterui_preview_load_view`: {}",
        last_dlerror()
    );
    {% if semantic_session_entry.is_some() %}
    // SAFETY: `handle` is a non-null handle returned by `dlopen`.
    let run_semantic_ptr = unsafe { dlsym(handle, c"waterui_preview_run_semantic".as_ptr()) };
    assert!(
        !run_semantic_ptr.is_null(),
        "Apple preview payload is missing `waterui_preview_run_semantic`: {}",
        last_dlerror()
    );
    {% endif %}

    // SAFETY: Symbols are exported by the payload built in the same Cargo
    // invocation against the same shared runtime. Keeping `handle` open for the
    // process lifetime keeps payload vtables and closures valid through teardown.
    let compose_fn: ComposeEnvFn = unsafe { std::mem::transmute(compose_ptr) };
    let load_view_fn: LoadViewFn = unsafe { std::mem::transmute(load_view_ptr) };
    {% if semantic_session_entry.is_some() %}
    let run_semantic_fn: RunSemanticFn = unsafe { std::mem::transmute(run_semantic_ptr) };
    (compose_fn, load_view_fn, run_semantic_fn)
    {% else %}
    (compose_fn, load_view_fn)
    {% endif %}
}

fn main() -> Result<(), waterui_apple::preview::PreviewError> {
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("Apple preview runner lives inside the apple-preview workspace");
    let resources = waterui::ResourceContext::new(
        workspace_root.join("resources/waterui_assets"),
        workspace_root.join("resources/fonts"),
    );
    let config = waterui_preview_protocol::run::PreviewRunConfig::load_from_env()
        .expect("the CLI writes the run configuration before exec");
    {% if let Some(session_entry) = semantic_session_entry %}
    let (compose_fn, load_view_fn, run_semantic_fn) = load_payload_entry();
    {{ session_entry }}(
        move |env| {
            let raw_in = Box::into_raw(Box::new(env)).cast();
            // SAFETY: `compose_fn` takes ownership of `Box<Environment>` and
            // returns a boxed `Environment` allocated by the shared `libstd`.
            let raw_out = unsafe { compose_fn(raw_in) };
            let composed: Box<waterui::env::Environment> = unsafe { Box::from_raw(raw_out.cast()) };
            *composed
        },
        move || {
            let raw = load_view_fn();
            // SAFETY: `load_view_fn` returns ownership of `Box<AnyView>`
            // allocated by the shared `libstd`.
            let view: Box<waterui::AnyView> = unsafe { Box::from_raw(raw.cast()) };
            *view
        },
        resources,
        config,
        move |session, config| {
            waterui_testing::preview::drive_semantic(
                session,
                config.mode(),
                config.content_deadline(),
                |app| {
                    // SAFETY: `run_semantic_fn` expects a valid `&mut SemanticApp<PreviewSession>`
                    // built against the shared `apple-runtime` dylib in the same Cargo invocation.
                    unsafe { run_semantic_fn(std::ptr::from_mut(app).cast()) }
                },
            )
        },
    )
    {% else %}
    let (compose_fn, load_view_fn) = load_payload_entry();
    {{ entry }}(
        move |env| {
            let raw_in = Box::into_raw(Box::new(env)).cast();
            // SAFETY: `compose_fn` takes ownership of `Box<Environment>` and
            // returns a boxed `Environment` allocated by the shared `libstd`.
            let raw_out = unsafe { compose_fn(raw_in) };
            let composed: Box<waterui::env::Environment> = unsafe { Box::from_raw(raw_out.cast()) };
            *composed
        },
        move || {
            let raw = load_view_fn();
            // SAFETY: `load_view_fn` returns ownership of `Box<AnyView>`
            // allocated by the shared `libstd`.
            let view: Box<waterui::AnyView> = unsafe { Box::from_raw(raw.cast()) };
            *view
        },
        resources,
        config,
    )
    {% endif %}
}
