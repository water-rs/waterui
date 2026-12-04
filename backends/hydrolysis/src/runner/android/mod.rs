//! The Android host runner (`src/runner/android`).
//!
//! Hydrolysis on Android is a Kotlin host (`android/host`, `android/gpu`)
//! owning a native session built here: one `AndroidHostWindow` of host
//! services behind a `RuntimeWindow`, one `AndroidSurface` GPU attachment
//! the Cherenkov engine presents through, one eventfd-woken executor on the
//! main `ALooper`, and one JNI surface (`jni.rs`) every entry point crosses.
//!
//! The app's own `cdylib` registers its app factory from `JNI_OnLoad`:
//!
//! ```ignore
//! hydrolysis::android::register_app(|env| {
//!     let mut env = waterui::configure_environment!(env);
//!     let style = Rc::new(Material3::defaults()) as Rc<dyn Style>;
//!     style.install_tokens(&mut env);
//!     (build_app(env), style)
//! });
//! ```
//!
//! Logging installs at `nativeInit`, which also receives the launch intent's
//! `waterui.log.level` extra — the level the CLI's `--logs` asked for.
//!
//! Session create/destroy, metrics, surface attach/resize/destroy, frame
//! transactions and input then arrive through `NativeBridge`'s JNI calls —
//! the Kotlin side never touches this module's internals directly.
//!
//! `water preview --platform android` creates no session at all: a
//! preview-mode cdylib registers `preview_runtime::run` through
//! [`register_preview`] instead of an app factory, and the preview
//! host's instrumentation invokes it through `PreviewBridge`'s JNI calls.

mod accessibility;
#[cfg(hydrolysis_android_cpu_painter)]
mod cpu;
#[cfg(hydrolysis_android_gpu_painter)]
mod gpu;
pub(crate) mod host;
#[cfg(hydrolysis_hwui_gpu)]
pub(crate) mod hosted_gpu;
#[cfg(hydrolysis_hwui)]
mod hwui;
mod ime;
pub(crate) mod jni;
#[cfg(any(hydrolysis_android_gpu_painter, hydrolysis_hwui_gpu))]
mod native_window;
mod platform_views;
mod preview;
#[cfg(hydrolysis_android_cherenkov)]
mod refresh;
#[cfg(hydrolysis_android_gpu_painter)]
mod startup;
#[cfg(hydrolysis_video_plane)]
pub(crate) mod video_plane;

use std::rc::Rc;
use std::sync::OnceLock;

use super::window::RootWindows;
use tracing::level_filters::LevelFilter;
use tracing_log::AsLog;
#[cfg(feature = "menu")]
use waterui_backend_core::app::DeclaredMenuBar;
#[cfg(not(feature = "menu"))]
use waterui_backend_core::app::NoMenuBar;
use waterui_backend_core::app::{App, AppMenuBar, AppParts, Windows};
use waterui_core::{Environment, contract_violation};

pub use preview::register_preview;

/// The text engine this build's painter uses: the HWUI platform shaper under
/// the HWUI backend, Parley under Cherenkov (GPU or CPU). The choice is a
/// build-time property — the same alias feeds the runtime, the mount and the
/// shortcut registry so they can never disagree.
#[cfg(hydrolysis_hwui)]
pub(super) type AndroidTextEngine = crate::text::HwuiTextEngine<crate::hwui::text::JniTextProvider>;
#[cfg(hydrolysis_android_cherenkov)]
pub(super) type AndroidTextEngine = crate::text::ParleyEngine;

/// The app factory the Kotlin host instantiates per session create.
///
/// The app cdylib registers it once at `JNI_OnLoad`, and every
/// `nativeCreateSession` invokes it with the assembled Android host
/// environment so a recreated activity gets a fresh `App`, not a reused tree.
type AppFactory = Box<dyn Fn(Environment) -> InstantiatedApp + Send + Sync>;

#[cfg(feature = "menu")]
pub(super) type AndroidMenuBar = Option<DeclaredMenuBar>;
#[cfg(not(feature = "menu"))]
pub(super) type AndroidMenuBar = NoMenuBar;

/// One application the factory instantiated: its parts, with the windows
/// already collected into the roots this host holds, and its style.
pub(crate) type InstantiatedApp = (
    AppParts<RootWindows<AndroidTextEngine>, AndroidMenuBar>,
    Rc<dyn crate::Style>,
);

static APP_FACTORY: OnceLock<AppFactory> = OnceLock::new();

/// Registers the app the Kotlin host mounts. Called once, from the app
/// cdylib's `JNI_OnLoad` — before that, `nativeCreateSession` fails with an
/// explicit error rather than mounting an empty window.
///
/// Calling it a second time breaks the contract: the factory is a singleton,
/// so a debug build panics and a release build logs the violation and keeps
/// the first factory.
pub fn register_app<W: Windows, M: AppMenuBar>(
    factory: impl Fn(Environment) -> (App<W, M>, Rc<dyn crate::Style>) + Send + Sync + 'static,
) {
    let factory: AppFactory = Box::new(move |env| {
        let (app, style) = factory(env);
        let parts = app.into_parts();
        let env = parts.env().clone();
        let parts = parts.map_windows(|windows| RootWindows::collect(windows, &env));
        #[cfg(feature = "menu")]
        let parts =
            parts.map_menu_bar(|menu_bar| menu_bar.into_declared().map(DeclaredMenuBar::new));
        #[cfg(not(feature = "menu"))]
        let parts = parts.map_menu_bar(|_| NoMenuBar);
        (parts, style)
    });
    // `register_app` may run on a non-UI JNI thread; the factory moves to
    // the UI thread on the first create.
    if APP_FACTORY.set(factory).is_err() {
        contract_violation!(
            "hydrolysis android: register_app was called twice; the first factory is kept"
        );
    }
}

/// Installs Android logging once: `log` records (wgpu, ndk) and `tracing`
/// records both land in logcat under the app's tag.
///
/// `level` is the launch intent's `waterui.log.level` extra the Kotlin host
/// passes through `nativeInit` — the CLI's `--logs` choice. `None` keeps the
/// INFO ceiling a launch without `--logs` has always had.
///
/// A panic hook forwards panic payloads there too — Android doesn't capture
/// stderr, so without this a native panic surfaces as a bare JNI exception
/// with no cause.
pub(crate) fn init_logging(level: Option<LevelFilter>) {
    let level = level.unwrap_or(LevelFilter::INFO);
    android_logger::init_once(android_logger::Config::default().with_max_level(level.as_log()));
    std::panic::set_hook(Box::new(|info| {
        let payload = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("unknown panic");
        let location = info.location().map_or_else(
            || "unknown location".to_owned(),
            |location| format!("{location}"),
        );
        // Write through __android_log_write rather than `log` — a panic must
        // never depend on logger state to reach logcat.
        android_log(format!("panic at {location}: {payload}").as_bytes());
    }));
    let _ = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(AndroidLogWriter)
        .with_ansi(false)
        .try_init();
    // Route `tracing` records emitted on `log`-subscribed spans through the
    // same logcat writer.
    tracing_log::LogTracer::init().ok();
}

/// A `tracing` writer that forwards each record to `__android_log_write`
/// under the `hydrolysis` tag.
struct AndroidLogWriter;

impl std::io::Write for AndroidLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        android_log(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for AndroidLogWriter {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        Self
    }
}

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: i32, tag: *const u8, text: *const u8) -> i32;
}

fn android_log(message: &[u8]) {
    // SAFETY: __android_log_write takes (priority, tag, text); tag/text are
    // NUL-terminated — a copy with a trailing NUL is sound and temporary.
    let tag = c"hydrolysis";
    let mut text = Vec::with_capacity(message.len() + 1);
    text.extend_from_slice(message);
    for byte in &mut text {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    text.push(0);
    // SAFETY: `tag` is a C string literal and `text` was NUL-terminated
    // above; both pointers stay valid for the call.
    unsafe {
        __android_log_write(4, tag.as_ptr().cast(), text.as_ptr().cast());
    }
}

/// The registered factory's next application, taken apart with its windows
/// in the form this host holds them, and its style — the entry point the
/// session-create path calls on the UI thread.
///
/// `None` after a [`contract_violation!`] when no app was registered: the
/// app cdylib must call `hydrolysis::android::register_app` from
/// `JNI_OnLoad`.
pub(crate) fn instantiate_app(env: Environment) -> Option<InstantiatedApp> {
    let Some(factory) = APP_FACTORY.get() else {
        contract_violation!(
            "hydrolysis android: no app registered — the app cdylib must call \
             hydrolysis::android::register_app from JNI_OnLoad; no session is created"
        );
        return None;
    };
    Some(factory(env))
}
