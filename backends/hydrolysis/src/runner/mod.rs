//! The hydrolysis runner: per-platform event loops around a shared
//! frame-driving core.
//!
//! - [`window`]: `FrameMode`/`RuntimeWindow` frame pump shared by all loops
//! - [`desktop`]: shared desktop window management (mount, popups, focus, close, termination)
//! - [`headless`]: pump-based runtime for tests and offscreen rendering
//! - [`winit_runner`] / [`web_runner`]: desktop and browser event loops
//! - [`fonts`]: resource font registration and CJK fallbacks
//! - [`diagnostics`]: opt-in frame timing reports

#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
use accesskit::{
    ActionRequest as AccessibilityActionRequest, TreeUpdate as AccessibilityTreeUpdate,
};
#[cfg(hydrolysis_cherenkov)]
use executor_core::try_init_local_executor;
use nami::Signal as _;
use std::cell::Cell;
#[cfg(hydrolysis_cherenkov)]
use std::collections::VecDeque;
use std::time::Duration;
use std::{cell::RefCell, rc::Rc};
#[cfg(hydrolysis_run)]
use waterui_backend_core::app::{App, AppMenuBar};
use waterui_backend_core::app::{WindowSink, Windows};
use waterui_backend_core::window::WindowParts;
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use waterui_backend_core::window::WindowState;
use waterui_core::Environment;
use waterui_core::Retain;
use waterui_core::handler::ViewBuilder;
use waterui_interaction::key::KeyPress;
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use waterui_structural_transition::ReduceMotion;
#[cfg(hydrolysis_cherenkov)]
use waterui_text::FontCollection;

// The JNI host exists only where a painter does: a painter-less Android
// build ships none of the session bridge the Kotlin side calls into.
#[cfg(hydrolysis_android_painter)]
pub mod android;
/// The Android accessibility publish protocol — consecutive-tree event
/// diffing and explore-by-touch hit testing — compiled on Android for the
/// JNI bridge and on host for its tests; dead elsewhere.
#[cfg(all(
    feature = "accessibility",
    any(target_os = "android", all(test, not(target_arch = "wasm32")))
))]
pub mod android_accessibility;
/// The `HydrolysisSession` callback table — compiled on Android for the
/// JNI bridge and on host for the Kotlin-agreement test; dead elsewhere.
#[cfg(any(target_os = "android", all(test, not(target_arch = "wasm32"))))]
pub mod android_methods;
/// The Apple hosts built on `cocoa-ui` views: `AppKit` on macOS and `UIKit` on
/// iOS/iPadOS.
#[cfg(hydrolysis_apple)]
mod apple;
/// The Linux Wayland/X11 desktop host.
#[cfg(hydrolysis_linux)]
pub mod linux;
// Bare wasm has no window pump to drive these modules' diagnostics
// and menu-bar plumbing.
/// The insets-region metrics the Android session's `set_metrics`
/// change-detects on — compiled on Android for the session and on host
/// for its tests; dead elsewhere.
#[cfg(any(target_os = "android", all(test, not(target_arch = "wasm32"))))]
pub mod android_metrics;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod content_tests;
#[cfg(any(
    hydrolysis_desktop_host,
    all(test, not(target_arch = "wasm32"), hydrolysis_cherenkov)
))]
mod desktop;
#[cfg_attr(all(target_arch = "wasm32", not(feature = "web")), allow(dead_code))]
#[cfg_attr(
    hydrolysis_hwui,
    expect(dead_code, reason = "the GPU pump is the sole diagnostics consumer")
)]
mod diagnostics;
/// The platform range-editing protocol state machine (UTF-16 ranges,
/// composition, selection) — compiled where a host speaks it and on host for
/// its tests; dead elsewhere.
#[cfg(any(hydrolysis_range_editing, all(test, not(target_arch = "wasm32"))))]
#[cfg(any(feature = "text-field", feature = "secure-field"))]
pub mod editing;
#[cfg(hydrolysis_cherenkov)]
mod executor;
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
mod headless;
/// The host UI-thread executor and its wake — compiled where a platform
/// schedules the frames (Android, Apple) and, because `eventfd` is
/// Linux-only, on a Linux host for the fd tests; dead elsewhere.
#[cfg(any(hydrolysis_frame_transaction, all(test, target_os = "linux")))]
pub mod host_executor;
pub mod ime;
#[cfg_attr(all(target_arch = "wasm32", not(feature = "web")), allow(dead_code))]
#[cfg(feature = "menu")]
pub mod menu_bar;
#[cfg(hydrolysis_cherenkov)]
mod semantic;
/// The windowed runner's SIGINT/SIGTERM/SIGHUP contract on Unix — compiled
/// where a desktop host needs it, and in test builds for its child-process
/// suite.
#[cfg(all(unix, not(target_os = "android"), any(hydrolysis_desktop_host, test)))]
mod termination;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
/// The web DOM accessibility mirror and its retained AccessKit tree state —
/// compiled on `wasm32` with `web` for the browser bridge and on host for its
/// unit tests; dead elsewhere.
#[cfg(all(
    feature = "accessibility",
    any(
        all(target_arch = "wasm32", feature = "web"),
        all(test, not(target_arch = "wasm32"))
    )
))]
mod web_accessibility;
#[cfg(any(
    all(target_arch = "wasm32", feature = "web"),
    all(test, not(target_arch = "wasm32"))
))]
mod web_deadline;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
mod web_runner;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use web_runner::yield_browser_macrotask;
// Bare wasm compiles the module for its profile types (the semantic runtime
// uses them everywhere) but has no window pump to call the rest.
// `pub` within the private `runner` module: the platform surfaces name
// `PaintedFrame` from outside `runner`.
#[cfg_attr(all(target_arch = "wasm32", not(feature = "web")), allow(dead_code))]
pub mod window;
#[cfg(hydrolysis_win32)]
mod windows;

use diagnostics::{RenderDiagnostics, RenderDiagnosticsConfig};
#[cfg(hydrolysis_cherenkov)]
use diagnostics::{RenderPhaseSample, elapsed_or_zero};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
use executor::{DrainExecutorOnDrop, HeadlessMainThreadExecutor};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
pub use headless::{HeadlessPumpResult, HeadlessRuntime, PreparedHeadlessState};
#[cfg(hydrolysis_cherenkov)]
pub use semantic::{SemanticPumpResult, SemanticRuntime};
// Bare wasm has no window model until `web` compiles the browser runner.
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "web"),
    hydrolysis_cherenkov
))]
use window::RuntimeWindow;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "web"),
    hydrolysis_cherenkov
))]
use window::{advance_runtime, handle_input_events};
// One frame's entry is shared by the headless `run`, the `#[cfg(test)]` suite,
// and the browser runner; the platform-transaction hosts reach it through
// `window::` itself, so it stays out of this re-export.
#[cfg(any(
    all(test, not(target_arch = "wasm32")),
    all(
        not(target_arch = "wasm32"),
        not(hydrolysis_desktop_host),
        not(hydrolysis_uikit),
        not(target_os = "android")
    ),
    all(target_arch = "wasm32", feature = "web")
))]
use window::{WindowFrame, render_window};
// Only the native headless/capture paths read frames back; the browser surface presents directly.
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
use window::{FrameReader, render_window_with_capture};
// `runtime_window_origin` is reached by desktop runners and by headless's
// accessibility-action path.
#[cfg(any(
    hydrolysis_desktop_host,
    all(test, not(target_arch = "wasm32"), hydrolysis_cherenkov),
    all(
        not(target_arch = "wasm32"),
        feature = "accessibility",
        hydrolysis_cherenkov
    )
))]
#[cfg(any(feature = "menu", feature = "color-picker"))]
use window::runtime_window_origin;
// Desktop runners pump events and window semantics through these.
#[cfg(any(
    hydrolysis_desktop_host,
    all(test, not(target_arch = "wasm32"), hydrolysis_cherenkov)
))]
use window::handle_input_events_with;
#[cfg(any(test, all(not(target_arch = "wasm32"), hydrolysis_desktop_host)))]
use window::pump_window_semantics;
// Names the `#[cfg(test)]` suite pulls through `super::`; kept out of the
// unconditional import so non-test builds report no unused names.
#[cfg(all(test, any(not(target_arch = "wasm32"), feature = "web")))]
use window::{
    FrameMode, axes_whose_limits_changed, clamp_window_size, reports_ui_idle,
    schedule_animation_update, schedule_redraw_or_refresh,
};
#[cfg(all(
    test,
    hydrolysis_gpu_painter,
    any(not(target_arch = "wasm32"), feature = "web")
))]
use window::{acquire_surface_frame, surface_error_requires_reconfigure};
// Frame and tree profiles are published to the inspector endpoint, which exists
// only where `waterui::inspector` and the `inspector` feature are enabled.
#[cfg(all(hydrolysis_inspector, hydrolysis_cherenkov))]
mod inspector;

#[cfg(any(
    hydrolysis_appkit,
    hydrolysis_win32,
    all(test, hydrolysis_desktop_host)
))]
pub use window::window_requires_transparency;
pub use window::{FrameCounters, FramePhases, FrameProfile};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
pub use window::{HeadlessHdrSnapshot, HeadlessSnapshot};

#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use waterui_core::contract_violation;

use crate::env::{parse_bool_env, parse_optional_positive_u64_env, parse_positive_u64_env};
use crate::platform::{InputEvent, KeyState, PlatformWindow};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
use crate::platform::{OffscreenPainter, OffscreenWindow};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use crate::readback::readback_surface_texture_rgba8;
#[cfg(hydrolysis_cherenkov)]
use crate::renderer::FontFamilyResolution;
#[cfg(all(hydrolysis_cherenkov, feature = "menu"))]
use crate::renderer::HydrolysisTextContextMenuMode;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::HydrolysisWindowOrigin;
use crate::renderer::MenuShortcutRegistry;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::PopupWindowManager;
use crate::renderer::{HydrolysisRenderer, KeyDelivery, KeyPressOutcome, SemanticCore};
#[cfg(hydrolysis_cherenkov)]
use crate::text::ParleyEngine;
use crate::time::Instant;

/// Subscribes every reactive input of a window declaration once, for the
/// window's whole lifetime: `title`, `frame`, `state`, `style`,
/// `background`, `level`, `attention`, `icon`, and `resize_increments`,
/// `min_size` and `max_size` when present.
///
/// Each subscription requests a refresh through
/// [`SemanticCore::refresh_watch`] — the same `FrameSignals::request_refresh`
/// wake every reactive read uses — so a binding an app flips while the
/// window is parked reaches the next pump, where `apply_properties`,
/// `apply_window_size_limits` and the accessibility root label re-read the
/// values. A per-frame watch cannot serve this: the frame watch registry
/// keeps a subscription for one unread frame, and an idle window runs no
/// frame to re-register it (water-rs/waterui#2131).
///
/// `background` is watched resolved, not raw: the resolved signal covers a
/// write to the declaration and everything the resolution reads — the theme
/// colour an `Opaque` or `Color` background resolves through — so a theme
/// switch repaints the clear colour of a window whose content reads no
/// theme token. `env`'s installed colour scheme is watched alongside: a
/// material background resolves to a constant, while its clear colour is
/// tinted in the scheme (water-rs/waterui#3548).
///
/// Both window kinds hold the returned guards as their last field so they
/// drop after the core — whose teardown owns every frame-scoped
/// subscription — in the outermost scope, the same tail position the
/// frame-level `lifecycle` teardown takes inside a flush (water-rs/waterui#1213).
///
/// The runtime's own writes land on the same flag — a resize writes
/// `frame`, so that write is one bounded extra frame, not a loop: the
/// frame the flag arms performs no further write to the declaration.
///
/// `env` must carry the installed theme — colour scheme and colour slots —
/// the resolved background reads; every runner installs it before mounting
/// a window.
fn subscribe_window_declaration_signals<E: crate::text::TextEngine, C, T>(
    window: &WindowParts<C, T>,
    env: &Environment,
    core: &SemanticCore<E>,
) -> Vec<Retain> {
    let mut watches = vec![
        core.refresh_watch(window.title()),
        core.refresh_watch(window.frame()),
        core.refresh_watch(window.state()),
        core.refresh_watch(window.style()),
        core.refresh_watch(window.title_visibility()),
        core.refresh_watch(window.titlebar_separator()),
        core.refresh_watch(&window.resolved_background(env)),
        core.refresh_watch(&waterui_controls::theme::current_color_scheme(env)),
        core.refresh_watch(window.level()),
        core.refresh_watch(window.attention()),
        core.refresh_watch(window.icon()),
    ];
    for signal in [
        window.resize_increments(),
        window.min_size(),
        window.max_size(),
    ]
    .into_iter()
    .flatten()
    {
        watches.push(core.refresh_watch(signal));
    }
    watches
}

/// The global executor and main-thread context every runner installs before
/// anything can spawn.
fn init_global_executor() -> waterui_backend_core::task::MainThreadContextGuard {
    waterui_backend_core::task::init_main_thread_runtime()
}

/// Installs the global executor, enters the main-thread runtime context, and
/// prepares inspection.
///
/// Only compiled when `hydrolysis/inspector` is enabled off wasm32; otherwise
/// runners call [`init_global_executor`] alone.
#[cfg(hydrolysis_inspector)]
fn init_main_thread_executors() -> (
    waterui_backend_core::task::MainThreadContextGuard,
    Option<waterui_backend_core::inspector::InspectorRuntime>,
) {
    let main_thread_context = init_global_executor();
    let inspector = waterui_backend_core::inspector::maybe_init_from_env("hydrolysis");
    (main_thread_context, inspector)
}

/// Physical pixels per logical pixel for offscreen rendering, from
/// `WATERUI_HYDROLYSIS_OFFSCREEN_SCALE`.
///
/// Offscreen output is usually viewed on a `HiDPI` display (a preview image in
/// docs, a snapshot opened on a laptop), where rendering one physical pixel per
/// logical pixel looks soft. Defaults to 2.
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
fn offscreen_scale_factor() -> f64 {
    const VARIABLE: &str = "WATERUI_HYDROLYSIS_OFFSCREEN_SCALE";
    const DEFAULT: f64 = 2.0;

    let Some(raw) = std::env::var_os(VARIABLE) else {
        return DEFAULT;
    };
    let Some(raw) = raw.to_str() else {
        contract_violation!("{VARIABLE} must be valid UTF-8; the scale stays {DEFAULT}");
        return DEFAULT;
    };
    let parsed = match raw.parse::<f64>() {
        Ok(parsed) => parsed,
        Err(error) => {
            contract_violation!(
                "{VARIABLE} must be a number, got {raw:?}: {error}; the scale stays {DEFAULT}"
            );
            return DEFAULT;
        }
    };
    if !(parsed.is_finite() && parsed > 0.0) {
        contract_violation!(
            "{VARIABLE} must be finite and positive, got {parsed}; the scale stays {DEFAULT}"
        );
        return DEFAULT;
    }
    parsed
}

/// The environment services this renderer provides: the localization catalog.
#[cfg(any(test, hydrolysis_platform_services))]
fn install_platform_services(env: &mut Environment) {
    #[cfg(any(test, hydrolysis_localization))]
    crate::localization::install(env);
}

fn queue_window_opener<E: crate::text::TextEngine>(
    pending_windows: &Rc<RefCell<Vec<window::RootWindow<E>>>>,
) -> Rc<dyn Fn(window::RootWindow<E>)> {
    let pending_windows = Rc::clone(pending_windows);
    Rc::new(move |window| {
        pending_windows.borrow_mut().push(window);
    })
}

fn install_core_window_openers<E: crate::text::TextEngine>(
    core: &mut SemanticCore<E>,
    opener: Rc<dyn Fn(window::RootWindow<E>)>,
) {
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    core.set_popup_window_manager(PopupWindowManager::from_opener(opener));
    #[cfg(not(any(feature = "menu", feature = "color-picker")))]
    let _ = (core, opener);
}

#[cfg(feature = "accessibility")]
pub fn install_accessibility_announcer(
    env: &mut Environment,
    record_history: bool,
    is_active: Option<Rc<dyn Fn() -> bool>>,
) -> crate::renderer::accessibility::AccessibilityAnnouncementChannel {
    if let Some(existing) = env
        .get::<crate::renderer::accessibility::AccessibilityAnnouncementChannel>()
        .cloned()
    {
        return existing;
    }
    let channel =
        crate::renderer::accessibility::AccessibilityAnnouncementChannel::new(record_history, None);
    env.insert(channel.clone());
    if waterui_accessibility::AccessibilityAnnouncer::from_env(env).is_none() {
        env.install(channel.announcer(is_active));
    }
    channel
}

fn install_window_registries<E: crate::text::TextEngine>(env: &mut Environment) {
    let _ = env.get_or_insert_with::<crate::renderer::WindowIdentities, _>(
        crate::renderer::WindowIdentities::default,
    );
    #[cfg(feature = "accessibility")]
    let _ = install_accessibility_announcer(env, false, None);
    let _ = env.get_or_insert_with::<MenuShortcutRegistry<E>, _>(MenuShortcutRegistry::default);
}

/// The exit status of an app that cannot start because the host has no GPU
/// Hydrolysis can render on.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "android")))]
const GPU_UNAVAILABLE_EXIT_CODE: i32 = 1;

/// Ends a native app whose host has no GPU Hydrolysis can render on — no
/// usable device or engine (or, for an offscreen host on the CPU painter, a
/// CPU engine that cannot start), or a first window whose surface failed for
/// good before it ever presented: the app cannot show anything, so the error is
/// logged and the process exits with a failure status instead of running
/// without a window.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "android")))]
fn exit_without_gpu(error: impl core::error::Error + Send + Sync + 'static) -> ! {
    tracing::error!(
        "{:#}; the app does not start",
        waterui_core::Error::from(error)
    );
    std::process::exit(GPU_UNAVAILABLE_EXIT_CODE)
}

#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use self::headless::HeadlessSurface;
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use crate::platform::HeadlessColorFormat;
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use waterui_backend_core::{
    install_application_resources,
    task::{RefreshRate, RuntimeProbe, monitored_local_executor_with_probes as monitored_local},
};
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
use waterui_controls::theme::ColorScheme;

// The headless offscreen `run` never exists on Android: `hydrolysis::run`
// must not silently dispatch an app to the one-shot offscreen pump there.
// The Android host's entry point is `runner::android` — a missing `run` is a
// compile error naming the real boundary, which is the plan's "no accidental
// Android-to-headless dispatch" made mechanical. The same holds on iOS, whose
// entry point is the `UIKit` host.
#[cfg(all(
    not(target_arch = "wasm32"),
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
/// Runs `app` once offscreen and returns — the headless one-shot `run` that
/// exists only where no platform runner can claim the entry point.
///
/// `app` is a factory, not a built value: the subscriber and executors are
/// installed before it runs, so events the application emits while building
/// its `App` reach the log (water-rs/waterui#2513).
///
/// When the host has no GPU Hydrolysis can render on, the error is logged and
/// the process exits with a failure status.
///
/// # Panics
/// Panics when the seeded environment lost its `MenuShortcutRegistry`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "public runner signature owns the caller Environment uniformly across all hosts"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    caller_env: Environment,
    style: impl crate::Style,
) {
    init_tracing();
    #[cfg(hydrolysis_inspector)]
    let (_main_thread_context, inspector) = init_main_thread_executors();
    #[cfg(not(hydrolysis_inspector))]
    let _main_thread_context = init_global_executor();
    #[cfg(hydrolysis_inspector)]
    let inspector_probe = inspector
        .as_ref()
        .map(|inspector| inspector.task_probe() as std::sync::Arc<dyn RuntimeProbe>);
    #[cfg(not(hydrolysis_inspector))]
    let inspector_probe: Option<std::sync::Arc<dyn RuntimeProbe>> = None;
    // This path renders each window once offscreen and returns; it owns no event
    // loop, so it supplies the headless executor rather than a platform one.
    // Keep a handle on the executor: the render loop below has to drive it, or
    // any async work a view starts (a `GpuView`'s `setup`, above all) never
    // completes and the frame is rendered against uninitialized state.
    let local_executor = executor::HeadlessMainThreadExecutor::thread_shared();
    // Declared before the runtime state below so it drops after it: closing
    // and draining the shared queue while this thread's locals are intact is
    // what keeps a still-queued task out of thread-local teardown (#332).
    let _executor_teardown = executor::DrainExecutorOnDrop::new(local_executor.clone());
    // This host paces frames itself rather than vsyncing against a panel, so
    // the executor budgets at the headless rate.
    let _ = try_init_local_executor(monitored_local(
        local_executor.clone(),
        RefreshRate::HEADLESS,
        inspector_probe,
    ));

    // Locale changes reach views through a mailbox, whose pump needs the
    // executor installed just above.
    waterui_locale::start_system_locale_listener();

    let mut host_env = Environment::new();
    #[cfg(hydrolysis_inspector)]
    waterui_backend_core::inspector::install(&mut host_env, inspector);
    #[cfg(any(test, hydrolysis_platform_services))]
    install_platform_services(&mut host_env);
    install_window_registries::<crate::text::ParleyEngine>(&mut host_env);
    #[cfg(feature = "menu")]
    host_env.insert(HydrolysisTextContextMenuMode::Overlay);
    // A headless host has no platform appearance: the scheme is Light
    // unless the application installs its own.
    host_env.insert(ReduceMotion::default());
    let mut env = crate::theme::assemble_app_environment(
        host_env,
        &caller_env,
        Some(&style),
        ColorScheme::Light,
    );
    install_application_resources(&mut env);

    // This host renders each window once and returns, so no window's closing
    // ends it and the last-window policy has nothing to decide. Its lifetime
    // is the pump's, not the app's, so the termination machine is never
    // started.
    let (windows, mut parts) = app(env).into_parts().take_windows();
    let mut env = parts.take_env();
    install_application_resources(&mut env);
    let pending_window_queue = Rc::new(RefCell::new(Vec::new()));
    let render_diagnostics_config = RenderDiagnosticsConfig::from_env();
    // App-level menu bar: arms its chords on the shared registry. The
    // headless host renders no chrome, so there is no surface to draw.
    #[cfg(feature = "menu")]
    if M::HAS_DECLARED
        && let Some(menu_bar) = parts.menu_bar().declared()
    {
        menu_bar::register_menu_bar::<crate::text::ParleyEngine>(menu_bar, &env);
    }
    let theme: Rc<dyn crate::theme::WidgetTheme> =
        crate::theme::resolve_runtime_style(&mut env, Rc::new(style));
    // The application's fonts, discovered once. Every window's renderer is
    // seeded from this collection, and a self-drawn component that typesets
    // text itself reads it out of the environment instead of enumerating the
    // system's fonts for itself.
    let fonts = crate::text::fonts::native_collection(&env);
    fonts.clone().install(&mut env);
    let painter = OffscreenPainter::select().unwrap_or_else(|error| exit_without_gpu(error));
    let identities = env
        .get::<crate::renderer::WindowIdentities>()
        .expect("install_window_registries seeds WindowIdentities")
        .clone();
    let window::RootWindows { initial, channels } = window::RootWindows::collect(windows, &env);
    let opener = queue_window_opener(&pending_window_queue);
    window::RootWindows::connect_channels(channels, &opener);
    let mut pending_windows = VecDeque::from(initial);
    while let Some(window) = pending_windows.pop_front() {
        if window.state().snapshot() == WindowState::Closed {
            continue;
        }
        let frame = crate::platform::validated_window_frame(window.frame().snapshot());
        let width = crate::num_cast::f32_as_u32(frame.width().max(1.0));
        let height = crate::num_cast::f32_as_u32(frame.height().max(1.0));
        let mut platform = OffscreenWindow::new(HeadlessSurface::on_painter_with_format(
            &painter,
            width,
            height,
            HeadlessColorFormat::SdrSrgb,
        ))
        .with_scale_factor(offscreen_scale_factor());
        platform.apply_properties(&window);
        let mut renderer = HydrolysisRenderer::with_engine(
            Rc::clone(&theme),
            ParleyEngine::from_collection(&fonts, FontFamilyResolution::Lenient),
        );
        #[cfg(waterui_feature = "capture")]
        renderer.set_offscreen_painter(&painter, FontFamilyResolution::Lenient);
        renderer.set_window_id(identities.mint_window_id());
        renderer.set_window_closable(window.is_closable());
        install_core_window_openers(&mut renderer, Rc::clone(&opener));
        let mut runtime =
            RuntimeWindow::new_painted(window, platform, renderer, render_diagnostics_config, &env);
        // The one offscreen frame is the window's only one: a surface that
        // failed for good has shown nothing and never can.
        if let WindowFrame::Failed(error) =
            render_window(&mut runtime, &env, &mut || local_executor.drain())
        {
            exit_without_gpu(error);
        }
        pending_windows.extend(pending_window_queue.borrow_mut().drain(..));
    }
}

/// Runs the application in the browser, drawing onto the page's canvas.
///
/// Available only when compiling hydrolysis for wasm32 with the `web` feature.
#[cfg(all(target_arch = "wasm32", feature = "web"))]
/// Runs `app` on the web runner for this wasm build.
///
/// `app` is a factory, not a built value: the panic hook and executor are
/// installed before it runs, matching every other `run` (see
/// water-rs/waterui#2513).
///
/// # Panics
/// Propagates panics from `web_runner::run`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "public runner signature owns the caller Environment uniformly across all hosts"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: Environment,
    style: impl crate::Style,
) {
    // The page has no stderr, so the default hook's report goes nowhere;
    // this one sends the message and location to `console.error`, and shows
    // it on the page: a panic traps the wasm instance, so the app is gone and
    // the page says why instead of freezing on its last frame.
    std::panic::set_hook(Box::new(|info| {
        console_error_panic_hook::hook(info);
        crate::platform::report_fatal_error(&info.to_string());
    }));
    let _main_thread_context = init_global_executor();
    web_runner::run(app, &env, style);
}

// The plan of record's Android host is the Kotlin `HydrolysisHostView`, not
// winit (no NativeActivity/GameActivity): `run` is absent on Android under
// every feature combination, so a winit-enabled Android build cannot
// silently dispatch to a windowing model the host does not have.
/// Runs `app` on the macOS `AppKit` host via `cocoa-ui`.
///
/// `app` is a factory, not a built value: the tracing subscriber and executors
/// are installed before it runs, so events the application emits while building
/// its `App` reach the log (water-rs/waterui#2513).
///
/// # Panics
/// When called off the main thread.
#[cfg(hydrolysis_appkit)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "public runner signature owns the caller Environment uniformly across all hosts"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: Environment,
    style: impl crate::Style,
) {
    apple::appkit::run(app, &env, style);
}

/// Runs `app` on the Linux Wayland/X11 host.
///
/// `WAYLAND_DISPLAY` selects Wayland when non-empty; otherwise `DISPLAY`
/// selects X11. Starting with neither fails fast in the host connector.
#[cfg(hydrolysis_linux)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "public runner signature owns the caller Environment uniformly across all hosts"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: Environment,
    style: impl crate::Style,
) {
    linux::run(app, &env, style);
}

/// Runs `app` on the native Win32 host.
///
/// `app` is a factory, not a built value: the tracing subscriber and executors
/// are installed before it runs, so events the application emits while building
/// its `App` reach the log (water-rs/waterui#2513).
#[cfg(hydrolysis_win32)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "public runner signature owns the caller Environment uniformly across all hosts"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: Environment,
    style: impl crate::Style,
) {
    windows::run(app, &env, style);
}

/// Runs `app` on the `UIKit` host and never returns: the process lives in
/// `UIApplicationMain`.
///
/// `app` is a factory, not a built value: the subscriber and executors are
/// installed before it runs, so events the application emits while building
/// its `App` reach the log (water-rs/waterui#2513).
#[cfg(hydrolysis_uikit)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M> + 'static,
    env: Environment,
    style: impl crate::Style,
) -> ! {
    apple::uikit::run(app, env, style)
}

/// Installs the process-wide tracing subscriber when `RUST_LOG` or
/// `WATERUI_LOG` (the level `water run --logs` sets) is set: the shared
/// [`waterui_backend_core::log::env_filter`], to stderr.
///
/// Entry points that run application code outside [`run`] — preview,
/// preview-test and MCP runtimes mount the app through `waterui-testing`
/// hosts — call it before that code executes. Idempotent: the first install
/// wins, so a caller that already set a subscriber (or a `run` that follows
/// an earlier `init_tracing`) is not disturbed. Android installs its logcat
/// writer at `nativeInit` instead, so this function does not exist there.
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
pub fn init_tracing() {
    use waterui_backend_core::log::{env_filter, log_requested};

    if !log_requested() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter())
        .with_writer(std::io::stderr)
        .try_init();
}
