//! `NSScreen` coordinate conversions, monitor placement, refresh-rate queries,
//! and `FullSizeContentView` titlebar safe-area calculation for the `AppKit`
//! host.
//!
//! `WaterUI`'s desktop window coordinate space has its origin at the primary
//! screen's top-left with `y` growing downward, while `AppKit` (`NSScreen`,
//! `NSWindow`, `NSEvent::mouseLocation`) has its origin at the primary
//! screen's bottom-left with `y` growing upward. Every conversion flips
//! against `NSScreen::screens(mtm).firstObject().frame().size.height`.

use std::num::NonZeroU32;

use cocoa_ui::MainThreadMarker;
use cocoa_ui::objc2_app_kit::{NSEvent, NSScreen};
use cocoa_ui::objc2_foundation::{NSNumber, ns_string};
use waterui_backend_core::task::RefreshRate;
use waterui_backend_core::window::{Monitor, MonitorSelector};
use waterui_core::layout::{LayoutDirection, Point, Rect, Size};
use waterui_core::{Str, contract_violation};
use waterui_layout::padding::EdgeInsets;

use crate::num_cast::f64_as_f32;
use crate::runner::desktop::placement::{FrameSpec, resolve_selector};

/// Flips an `AppKit` screen rectangle `(x, y, width, height)` (bottom-left
/// origin, `y` up) into `WaterUI` top-left logical screen coordinates (`y`
/// down) using `primary_height`.
#[must_use]
pub(super) fn cocoa_rect_to_top_left(
    (x, y, width, height): FrameSpec,
    primary_height: f64,
) -> FrameSpec {
    (x, primary_height - (y + height), width, height)
}

/// Flips a `WaterUI` top-left logical screen rectangle `(x, y, width, height)`
/// into `AppKit` bottom-left screen coordinates using `primary_height`.
#[must_use]
pub(super) fn top_left_rect_to_cocoa(
    (x, y, width, height): FrameSpec,
    primary_height: f64,
) -> cocoa_ui::Rect {
    cocoa_ui::Rect::new(x, primary_height - (y + height), width, height)
}

/// Flips an `AppKit` screen point `(x, y)` (bottom-left origin) into `WaterUI`
/// top-left logical screen coordinates using `primary_height`.
#[must_use]
pub(super) fn cocoa_point_to_top_left((x, y): (f64, f64), primary_height: f64) -> (f64, f64) {
    (x, primary_height - y)
}

/// Computes the `WindowSafeArea` `EdgeInsets` for a window's content area of
/// `content_size` (`(width, height)`) and `NSWindow::contentLayoutRect`
/// (`(x, y, width, height)` in window base bottom-left coordinates).
///
/// For an ordinary `Titled` or `Borderless` window, `contentLayoutRect` covers
/// the entire content view and every inset is zero. For a
/// `FullSizeContentView` window, the titlebar band sits above
/// `layout_rect.y + layout_rect.height`, producing the top safe-area inset.
#[must_use]
pub(super) fn full_size_content_safe_area(
    (content_width, content_height): (f64, f64),
    (layout_x, layout_y, layout_width, layout_height): FrameSpec,
    direction: LayoutDirection,
) -> EdgeInsets {
    let left = layout_x.max(0.0);
    let bottom = layout_y.max(0.0);
    let right = (content_width - (layout_x + layout_width)).max(0.0);
    let top = (content_height - (layout_y + layout_height)).max(0.0);
    let (leading, trailing) = match direction {
        LayoutDirection::LeftToRight => (left, right),
        LayoutDirection::RightToLeft => (right, left),
    };
    EdgeInsets::new(
        f64_as_f32(top),
        f64_as_f32(bottom),
        f64_as_f32(leading),
        f64_as_f32(trailing),
    )
}

/// The primary `NSScreen`'s height in points — the Cocoa y-flip pivot.
pub(super) fn primary_screen_height(mtm: MainThreadMarker) -> Option<f64> {
    NSScreen::screens(mtm)
        .firstObject()
        .map(|screen| screen.frame().size.height)
}

/// An `NSScreen`'s `CGDirectDisplayID` (`NSScreenNumber` in
/// `deviceDescription`).
pub(super) fn screen_number_id(screen: &NSScreen) -> Option<u32> {
    screen
        .deviceDescription()
        .objectForKey(ns_string!("NSScreenNumber"))
        .and_then(|object| object.downcast::<NSNumber>().ok())
        .map(|number| number.unsignedIntValue())
}

/// The fastest connected display's refresh rate, for the executor's frame
/// budget.
pub(super) fn max_screen_refresh_rate(mtm: MainThreadMarker) -> RefreshRate {
    let fastest = NSScreen::screens(mtm)
        .iter()
        .map(|screen| screen.maximumFramesPerSecond())
        .max()
        .filter(|fps| *fps > 0);
    fastest.map_or_else(
        || {
            tracing::info!(
                target: "waterui::runtime_guard",
                "display refresh rate is unavailable; budgeting frames at the nominal rate"
            );
            RefreshRate::HEADLESS
        },
        |fps| {
            let hertz = u32::try_from(fps).expect("the filtered positive rate fits a `u32`");
            RefreshRate::from_millihertz(
                NonZeroU32::new(hertz * 1000).expect("a refresh rate of at least 1 Hz"),
            )
        },
    )
}

/// Resolves `selector` against the live `NSScreen` list and returns the public
/// [`Monitor`] in `WaterUI` top-left logical coordinates.
pub(super) fn resolve_placement_monitor(
    mtm: MainThreadMarker,
    selector: MonitorSelector,
    focused_screen_id: Option<u32>,
) -> Option<Monitor> {
    let screens = NSScreen::screens(mtm);
    let primary_height = screens
        .firstObject()
        .map(|primary| primary.frame().size.height)?;
    let mut frames = Vec::with_capacity(screens.len());
    let mut visible_frames = Vec::with_capacity(screens.len());
    let mut scales = Vec::with_capacity(screens.len());
    let mut names = Vec::with_capacity(screens.len());
    let mut focused = None;

    for (index, screen) in screens.iter().enumerate() {
        let frame = screen.frame();
        frames.push(cocoa_rect_to_top_left(
            (
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
            ),
            primary_height,
        ));
        let visible = screen.visibleFrame();
        visible_frames.push(cocoa_rect_to_top_left(
            (
                visible.origin.x,
                visible.origin.y,
                visible.size.width,
                visible.size.height,
            ),
            primary_height,
        ));
        scales.push(screen.backingScaleFactor());
        names.push(Some(Str::from(screen.localizedName().to_string())));
        if focused_screen_id.is_some() && screen_number_id(&screen) == focused_screen_id {
            focused = Some(index);
        }
    }

    let pointer = {
        let location = NSEvent::mouseLocation();
        Some(cocoa_point_to_top_left(
            (location.x, location.y),
            primary_height,
        ))
    };

    let Some(index) = resolve_selector(selector, &frames, Some(0), pointer, focused, false) else {
        contract_violation!(
            "hydrolysis appkit: Window::placement asked for {selector:?} but AppKit reports zero screens; the window is not placed"
        );
        return None;
    };

    let (x, y, width, height) = frames[index];
    let (vx, vy, vw, vh) = visible_frames[index];
    Some(Monitor::new(
        Rect::new(
            Point::new(f64_as_f32(x), f64_as_f32(y)),
            Size::new(f64_as_f32(width), f64_as_f32(height)),
        ),
        Rect::new(
            Point::new(f64_as_f32(vx), f64_as_f32(vy)),
            Size::new(f64_as_f32(vw), f64_as_f32(vh)),
        ),
        scales[index],
        names[index].clone(),
    ))
}

#[cfg(test)]
mod tests {
    use waterui_core::layout::LayoutDirection;
    use waterui_layout::padding::EdgeInsets;

    use super::{
        cocoa_point_to_top_left, cocoa_rect_to_top_left, full_size_content_safe_area,
        top_left_rect_to_cocoa,
    };

    #[test]
    fn cocoa_and_top_left_rects_round_trip() {
        let primary_height = 900.0;
        let top_left = (100.0, 50.0, 640.0, 480.0);
        let cocoa = top_left_rect_to_cocoa(top_left, primary_height);
        assert_eq!(cocoa.origin.x, 100.0);
        assert_eq!(cocoa.origin.y, 370.0);
        assert_eq!(cocoa.size.width, 640.0);
        assert_eq!(cocoa.size.height, 480.0);
        assert_eq!(
            cocoa_rect_to_top_left(
                (
                    cocoa.origin.x,
                    cocoa.origin.y,
                    cocoa.size.width,
                    cocoa.size.height,
                ),
                primary_height,
            ),
            top_left
        );
    }

    #[test]
    fn secondary_monitor_above_primary_flips_to_negative_top_left_y() {
        // Secondary 1080p monitor stacked directly above a 900pt primary screen:
        // Cocoa y = 900..1980 -> top-left y = -1080..0.
        assert_eq!(
            cocoa_rect_to_top_left((0.0, 900.0, 1920.0, 1080.0), 900.0),
            (0.0, -1080.0, 1920.0, 1080.0)
        );
        assert_eq!(
            cocoa_point_to_top_left((500.0, 1000.0), 900.0),
            (500.0, -100.0)
        );
    }

    #[test]
    fn full_size_content_safe_area_extracts_titlebar_band() {
        // Content height 600, titlebar occupies top 28pt -> contentLayoutRect is (0, 0, 800, 572).
        let insets = full_size_content_safe_area(
            (800.0, 600.0),
            (0.0, 0.0, 800.0, 572.0),
            LayoutDirection::LeftToRight,
        );
        assert_eq!(insets, EdgeInsets::new(28.0, 0.0, 0.0, 0.0));

        // Ordinary titled window: contentLayoutRect matches content bounds -> zero insets.
        let ordinary = full_size_content_safe_area(
            (800.0, 600.0),
            (0.0, 0.0, 800.0, 600.0),
            LayoutDirection::LeftToRight,
        );
        assert_eq!(ordinary, EdgeInsets::default());

        // Asymmetric horizontal insets flip leading/trailing under RTL.
        let rtl = full_size_content_safe_area(
            (800.0, 600.0),
            (10.0, 4.0, 770.0, 568.0),
            LayoutDirection::RightToLeft,
        );
        assert_eq!(rtl, EdgeInsets::new(28.0, 4.0, 20.0, 10.0));
    }
}
