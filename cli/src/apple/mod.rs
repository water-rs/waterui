//! Apple platform support.

/// `.app` bundle assembly without an Xcode project.
pub mod app_bundle;
/// Apple backend implementation.
pub mod backend;
/// Apple device detection and management.
pub mod device;
pub(crate) mod dynamic_runtime;
/// XCFramework and Swift package assembly for native hosts.
pub mod embedded;
/// macOS local device gestures and screenshot.
#[cfg(target_os = "macos")]
pub mod local;
/// Non-macOS stub for local Apple automation APIs.
#[cfg(not(target_os = "macos"))]
pub mod local {
    use std::path::Path;

    use eyre::eyre;

    use crate::toolchain::Host;

    /// Information about a macOS window.
    #[derive(Debug, Clone)]
    pub struct WindowInfo {
        /// The window ID (used for screencapture -l).
        window_id: u32,
        /// The window title/name.
        name: String,
        /// The owning process ID.
        owner_pid: i32,
        /// The owning application name.
        owner_name: String,
        /// Window layer (0 = normal windows).
        layer: i32,
    }

    impl WindowInfo {
        /// The window ID (used for `screencapture -l`).
        #[must_use]
        pub const fn window_id(&self) -> u32 {
            self.window_id
        }

        /// The window title/name.
        #[must_use]
        pub fn name(&self) -> &str {
            &self.name
        }

        /// The owning process ID.
        #[must_use]
        pub const fn owner_pid(&self) -> i32 {
            self.owner_pid
        }

        /// The owning application name.
        #[must_use]
        pub fn owner_name(&self) -> &str {
            &self.owner_name
        }

        /// Window layer (0 = normal windows).
        #[must_use]
        pub const fn layer(&self) -> i32 {
            self.layer
        }
    }

    fn unsupported() -> eyre::Report {
        eyre!("apple::local is only supported on macOS")
    }

    fn unsupported_async<T>() -> impl std::future::Future<Output = eyre::Result<T>> {
        std::future::ready(Err(unsupported()))
    }

    /// Stub: local window enumeration is unavailable outside macOS.
    ///
    /// # Errors
    ///
    /// Always returns an unsupported-platform error.
    pub fn list_windows_by_pid(_pid: i32) -> eyre::Result<Vec<WindowInfo>> {
        Err(unsupported())
    }

    /// Stub: local screenshot is unavailable outside macOS.
    pub fn screenshot(
        _host: &Host,
        _output: &Path,
    ) -> impl std::future::Future<Output = eyre::Result<()>> {
        unsupported_async()
    }

    /// Stub: local screenshot is unavailable outside macOS.
    pub fn screenshot_bytes(
        _host: &Host,
    ) -> impl std::future::Future<Output = eyre::Result<Vec<u8>>> {
        unsupported_async()
    }

    /// Stub: local screenshot is unavailable outside macOS.
    pub fn screenshot_window(
        _host: &Host,
        _window_id: u32,
        _output: &Path,
    ) -> impl std::future::Future<Output = eyre::Result<()>> {
        unsupported_async()
    }

    /// Stub: local screenshot is unavailable outside macOS.
    pub fn screenshot_window_bytes(
        _host: &Host,
        _window_id: u32,
    ) -> impl std::future::Future<Output = eyre::Result<Vec<u8>>> {
        unsupported_async()
    }

    /// Stub: local tap is unavailable outside macOS.
    pub fn tap(
        _host: &Host,
        _x: u32,
        _y: u32,
    ) -> impl std::future::Future<Output = eyre::Result<()>> {
        unsupported_async()
    }

    /// Stub: local swipe is unavailable outside macOS.
    pub fn swipe(
        _host: &Host,
        _from: (u32, u32),
        _to: (u32, u32),
        _duration_ms: Option<u32>,
    ) -> impl std::future::Future<Output = eyre::Result<()>> {
        unsupported_async()
    }

    /// Stub: local text input is unavailable outside macOS.
    pub fn text(_host: &Host, _input: &str) -> impl std::future::Future<Output = eyre::Result<()>> {
        unsupported_async()
    }
}
/// Network Extension packet tunnel provider assembly.
pub mod network_extension;
/// Apple platform configuration.
pub mod physical;
pub mod platform;
/// Development provisioning profiles: validation and `xcodebuild` acquisition.
#[cfg(target_os = "macos")]
pub mod provisioning;
/// The `water test-runner` target runners (cargo/nextest plumbing).
#[cfg(target_os = "macos")]
pub mod test_runner;
/// Apple toolchain management.
pub mod toolchain;
/// WidgetKit extension assembly from `#[widget]` declaration records.
pub mod widgets;
