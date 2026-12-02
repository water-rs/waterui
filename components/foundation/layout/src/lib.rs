#![no_std]
#![cfg_attr(
    test,
    allow(
        clippy::float_cmp,
        reason = "tests assert exact layout geometry values"
    )
)]
//! Layout building blocks for `WaterUI`.
//!
//! This crate bridges the declarative [`View`](waterui_core::View) system with
//! the imperative, backend-driven layout pass. It contains:
//!
//! - the low-level [`Layout`] trait and its geometry helpers,
//! - reusable containers such as [`spacer()`], [`padding::Padding`], and stacks,
//! - thin wrappers (for example [`scroll()`]) that signal backend-specific
//!   behaviour.
//!
//! # Logical Pixels (Points)
//!
//! All layout values use **logical pixels** (points/dp) - the same unit as design
//! tools like Figma, Sketch, and Adobe XD. Native backends handle conversion to
//! physical pixels based on screen density:
//!
//! - iOS/macOS: Uses points natively
//! - Android: Converts dp → pixels via `displayMetrics.density`
//!
//! This ensures `spacing(8.0)` or `width(100.0)` renders at the same physical
//! size across all platforms, matching your design specifications exactly.
//!
//! # Example
//!
//! ```rust
//! use waterui::prelude::*;
//!
//! pub fn toolbar() -> impl View {
//!     hstack((
//!         text("WaterUI"),
//!         spacer(),
//!         vstack((text("Docs"), text("Blog"))),
//!     ))
//!     .spacing(8.0) // 8pt spacing - same as Figma/Sketch
//! }
//! ```
//!
//! For a broader tour see the crate README.

extern crate alloc;

pub use waterui_core::layout::*;

pub mod alignment;
mod collections;
mod containers;
mod direction;
mod modifiers;
mod transform;

pub use direction::{AutomaticLayoutDirection, layout_direction};
pub use transform::{Affine2, Vec2};

pub use collections::{grid, pager, scroll};
pub use containers::{absolute, aspect_ratio, container, frame, resizable_split, spacer};
pub use modifiers::{alignment_guide, background, overlay, padding, report_size, safe_area};

pub use spacer::{Spacer, spacer, spacer_min};
pub mod stack;

pub use grid::{Grid, GridRow, grid, grid_row};
pub use pager::{Pager, PagerConfig, PagerPages};
pub use scroll::{
    IntoScrollDriver, ScrollCollectionId, ScrollController, ScrollDriver, ScrollItemTarget,
    ScrollRequest, ScrollTarget, ScrollView, scroll, scroll_both, scroll_horizontal,
};

pub use alignment::{
    Bottom, BottomLeading, BottomTrailing, Center, FirstBaseline, LastBaseline, Leading, Top,
    TopLeading, TopTrailing, Trailing,
};
pub use alignment_guide::{HorizontalAlignmentGuide, VerticalAlignmentGuide};
pub use aspect_ratio::{AspectRatio, AspectRatioLayout, ContentMode, aspect_ratio};
pub use container::LazyContainer;
pub use resizable_split::{
    IntoSplitPane, ResizableSplit, ResizableSplitConfig, SplitDividerStyle, SplitOrientation,
    SplitPane, SplitPaneSlot, SplitPanes,
};

pub use background::{BackgroundLayout, BackgroundView, background};
pub use overlay::{Overlay, OverlayLayout, overlay};
pub use report_size::ReportSize;
pub use safe_area::{EdgeSet, IgnoreSafeArea, SafeAreaRegions};

pub use absolute::{
    Absolute, AbsoluteLayout, PinConstraints, PositionExt, PositionTarget, PositionedChild,
    PositionedLayout, absolute,
};

#[cfg(test)]
mod tests;
