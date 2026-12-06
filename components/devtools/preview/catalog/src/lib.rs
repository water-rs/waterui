//! Standard `#[preview]` cases for the `WaterUI` component catalog.
//!
//! Every rendering entry of `waterui::catalog` has cases here, tagged with
//! `#[preview(component = …, variant = …)]`. Backends and Hydrolysis style
//! packages render this crate with `water preview --all`, so their galleries
//! and coverage compare case by case.

#[cfg(feature = "containers")]
pub mod containers;
#[cfg(feature = "controls")]
pub mod controls;
#[cfg(all(test, feature = "full"))]
mod coverage_tests;
#[cfg(feature = "effects")]
pub mod effects;
#[cfg(feature = "graphics")]
pub mod graphics;
#[cfg(feature = "media")]
pub mod media;
#[cfg(feature = "presentation")]
pub mod presentation;
#[cfg(feature = "primitives")]
pub mod primitives;
#[cfg(feature = "structure")]
pub mod structure;
#[cfg(feature = "web")]
pub mod web;

#[cfg(feature = "controls")]
use waterui::app::{App, Windows};
#[cfg(feature = "controls")]
use waterui::prelude::*;

waterui::catalog_cases!();

/// The application entry the preview host links against; it shows the
/// control cases on one screen.
#[cfg(feature = "controls")]
pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("WaterUI catalog", controls::overview))
}
