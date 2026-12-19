//! Lucide Icons for `WaterUI`.
//!
//! This crate provides 1500+ Lucide icons as SVG components for native rendering.
//!
//! # License
//!
//! Icons are licensed under **ISC** by Lucide Contributors.
//! See [LICENSE](https://github.com/lucide-icons/lucide/blob/main/LICENSE)
//! for full license text.
//!
//! # Features
//!
//! - `svg` (default) - Icons backed by SVG paths
//! - `webfont` - Icons as styled text using Lucide font (requires font installation)
//!
//! # Usage
//!
//! ```
//! use waterui_icons_lucide as lucide;
//!
//! // Every icon constructor returns `waterui_icon::Icon`
//! let _house = lucide::house();
//! let _settings = lucide::settings();
//! let _user = lucide::user();
//!
//! // Or access the raw SVG path data
//! let _paths = [lucide::HOUSE_PATH, lucide::SETTINGS_PATH];
//! ```
//!
//! # Icon Naming
//!
//! Icon names use `snake_case` in Rust, converted from the original kebab-case names:
//! - `arrow-left` → `arrow_left()` / `ARROW_LEFT_PATH`
//! - `circle-check` → `circle_check()` / `CIRCLE_CHECK_PATH`
//! - `file-text` → `file_text()` / `FILE_TEXT_PATH`
//!
//! All icons render at 24x24 points by default (standard Lucide size).

#![no_std]

pub use waterui_icon::Icon;

#[cfg(feature = "svg")]
pub use waterui_icon::Svg;

#[cfg(feature = "webfont")]
pub use waterui_icon::IconGlyph;

// Include the auto-generated icon definitions
// This generates:
// - `ICON_NAME_PATH` constants with SVG path data
// - `icon_name()` functions returning `Icon`
include!(concat!(env!("OUT_DIR"), "/icons.rs"));

#[cfg(all(test, feature = "svg"))]
mod tests {
    use super::*;

    /// A `<path>` element whose `d` opens with a relative `m` is anchored at
    /// its own element's origin: joining it after another element inserts an
    /// absolute `M0 0` first, while its implicit line segments stay relative.
    #[test]
    fn relative_moveto_elements_are_reanchored_at_the_origin() {
        assert_eq!(X_PATH, "M18 6 6 18 M0 0 m6 6 12 12");
        assert!(ARROW_RIGHT_PATH.ends_with(" M0 0 m12 5 7 7-7 7"));
        assert!(DOWNLOAD_PATH.ends_with(" M0 0 m7 10 5 5 5-5"));
    }
}
