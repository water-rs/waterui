//! Standard `#[preview]` cases for the `WaterUI` component catalog.
//!
//! Every rendering entry of `waterui::catalog` has cases here, tagged with
//! `#[preview(component = …, variant = …)]`. Backends and Hydrolysis style
//! packages render this crate with `water preview --all`, so their galleries
//! and coverage compare case by case.

pub mod containers;
pub mod controls;
#[cfg(test)]
mod coverage_tests;
pub mod effects;
pub mod graphics;
pub mod media;
pub mod presentation;
pub mod primitives;
pub mod structure;
pub mod web;

use waterui::app::{App, Windows};
use waterui::prelude::*;

waterui::catalog_cases!();

/// The application entry the preview host links against; it shows the
/// control cases on one screen.
pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("WaterUI catalog", controls::overview))
}
