//! The Apple hosts: Hydrolysis windows realized on `cocoa-ui` views.
//!
//! Each host owns the application and its windows through `cocoa-ui` and
//! drives the shared frame transaction from a display link; this module
//! holds everything that does not depend on which kit — `UIKit` or `AppKit` —
//! hosts the view.
//!
//! - [`surface`]: the engine-presented Metal surface over a view handle
//! - [`session`]: one `UIKit` scene's frame transaction and its platform publishes
//! - [`text_input`]: the `TextInputClient` document over the editing session
//! - [`input`]: `cocoa-ui` surface events as renderer input events
//! - [`accessibility`]: the accessibility tree publish and action routing
//! - [`appkit`]: the `AppKit` macOS desktop host
//! - [`uikit`]: the `UIKit` iOS/iPadOS host

#[cfg(feature = "accessibility")]
mod accessibility;
#[cfg(hydrolysis_appkit)]
pub(super) mod appkit;
mod input;
#[cfg(hydrolysis_uikit)]
mod session;
mod surface;
mod text_input;
#[cfg(hydrolysis_uikit)]
pub(super) mod uikit;

/// The process-wide main-thread executor every Apple host drains.
pub(super) type AppleExecutor =
    crate::runner::host_executor::HostMainThreadExecutor<cocoa_ui::main_queue::MainQueueWake>;

/// The framework colour scheme for the one `cocoa-ui` reports.
pub(super) const fn framework_scheme(
    scheme: cocoa_ui::ColorScheme,
) -> waterui_controls::theme::ColorScheme {
    match scheme {
        cocoa_ui::ColorScheme::Light => waterui_controls::theme::ColorScheme::Light,
        cocoa_ui::ColorScheme::Dark => waterui_controls::theme::ColorScheme::Dark,
    }
}

/// The `cocoa-ui` colour scheme matching the framework's active scheme.
#[cfg(hydrolysis_appkit)]
pub(super) const fn cocoa_scheme(
    scheme: waterui_controls::theme::ColorScheme,
) -> cocoa_ui::ColorScheme {
    match scheme {
        waterui_controls::theme::ColorScheme::Light => cocoa_ui::ColorScheme::Light,
        waterui_controls::theme::ColorScheme::Dark => cocoa_ui::ColorScheme::Dark,
    }
}
