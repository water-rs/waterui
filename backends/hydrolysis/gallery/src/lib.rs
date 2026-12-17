//! Gallery entry crate rendering `waterui-catalog` through Hydrolysis.
//!
//! Omits the `web` category so headless Linux Lavapipe builds without a
//! bundled browser engine while reporting `web_view` as `feature_disabled`
//! in the catalog coverage table.

pub use waterui_catalog::app;
