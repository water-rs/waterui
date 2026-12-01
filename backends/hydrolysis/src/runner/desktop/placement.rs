//! Host-independent monitor selection for `Window::placement`
//! (water-rs/waterui#1302).
//!
//! Each desktop host enumerates its monitors and queries its platform pointer
//! position, then hands the frames and indices to [`resolve_selector`] so the
//! fallback, containment and nearest-monitor rules stay identical across
//! `AppKit`, Wayland/X11, Win32 and winit.

use waterui_backend_core::window::MonitorSelector;
use waterui_core::contract_violation;

/// One monitor's bounds — `(x, y, width, height)`, edges exclusive on the
/// far side.
pub type FrameSpec = (f64, f64, f64, f64);

/// The monitor a [`MonitorSelector`] resolves to.
///
/// `frames`, `pointer` and `focused` share one coordinate space (the caller
/// picks physical pixels or logical points; containment is unaffected by
/// which). `primary` is the platform's primary-monitor index, `focused` the
/// index of the monitor holding the application's focused window, `pointer`
/// the global pointer position, and `wayland` marks a Wayland display — the
/// one platform with neither a global pointer query nor a primary monitor.
///
/// Deliberate rules:
/// - `Focused` with no focused window (or a focused monitor that vanished
///   mid-resolution) resolves as `Primary` — the API's documented rule.
/// - `Pointer` with the pointer outside every frame — a gap between
///   monitors — resolves to the nearest frame by distance.
/// - A missing `primary` is legitimate only on Wayland, where index 0
///   stands in. On every other platform a missing primary with monitors
///   present is a contract violation.
/// - A missing `pointer` is legitimate only on Wayland: it warns once and
///   resolves to the first monitor. Everywhere else the position was
///   queryable and its absence is a contract violation.
///
/// `None` only when `frames` is empty.
pub fn resolve_selector(
    selector: MonitorSelector,
    frames: &[FrameSpec],
    primary: Option<usize>,
    pointer: Option<(f64, f64)>,
    focused: Option<usize>,
    wayland: bool,
) -> Option<usize> {
    if frames.is_empty() {
        return None;
    }
    let primary = match primary.filter(|index| *index < frames.len()) {
        Some(index) => index,
        // Wayland reports no primary monitor at all; index 0 stands in.
        None if wayland => 0,
        None => {
            contract_violation!(
                "hydrolysis runner: {selector:?} cannot resolve — primary_monitor() \
                 reported none while {} monitors exist; the first monitor stands in",
                frames.len()
            );
            0
        }
    };
    Some(match selector {
        MonitorSelector::Primary => primary,
        MonitorSelector::Focused => focused
            .filter(|index| *index < frames.len())
            .unwrap_or(primary),
        MonitorSelector::Pointer => match pointer {
            Some(point) => frames
                .iter()
                .position(|frame| frame_contains(*frame, point))
                .unwrap_or_else(|| nearest_frame(frames, point)),
            None if wayland => {
                tracing::warn!(
                    "window placement: MonitorSelector::Pointer cannot see the global pointer \
                     on Wayland; resolving to the first monitor"
                );
                0
            }
            None => {
                contract_violation!(
                    "hydrolysis runner: {selector:?} got no pointer position from a platform \
                     that answers the query; the primary monitor stands in"
                );
                primary
            }
        },
    })
}

/// Whether `frame` contains `point` — the far edges are exclusive.
pub fn frame_contains((x, y, width, height): FrameSpec, (px, py): (f64, f64)) -> bool {
    px >= x && px < x + width && py >= y && py < y + height
}

/// Squared distance from `point` to `frame` — zero inside, the gap distance
/// outside. Squared ordering suffices; no square root is needed.
fn frame_distance_sq((x, y, width, height): FrameSpec, (px, py): (f64, f64)) -> f64 {
    let dx = if px < x {
        x - px
    } else if px > x + width {
        px - (x + width)
    } else {
        0.0
    };
    let dy = if py < y {
        y - py
    } else if py > y + height {
        py - (y + height)
    } else {
        0.0
    };
    dx.mul_add(dx, dy * dy)
}

/// The frame nearest `point` — where a pointer resting in a gap between
/// monitors is said to be.
fn nearest_frame(frames: &[FrameSpec], point: (f64, f64)) -> usize {
    frames
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            frame_distance_sq(**a, point).total_cmp(&frame_distance_sq(**b, point))
        })
        .map(|(index, _)| index)
        .expect(
            "nearest_frame: frames is non-empty (resolve_selector returns before calling it on none)",
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: FrameSpec = (0.0, 0.0, 1600.0, 1200.0);
    const RIGHT: FrameSpec = (1600.0, 0.0, 1920.0, 1080.0);
    const TALL: FrameSpec = (3520.0, -200.0, 1200.0, 1900.0);

    #[test]
    fn primary_resolves_the_flagged_monitor() {
        let frames = [LEFT, RIGHT, TALL];
        assert_eq!(
            resolve_selector(
                MonitorSelector::Primary,
                &frames,
                Some(1),
                None,
                None,
                false
            ),
            Some(1)
        );
        assert_eq!(
            resolve_selector(MonitorSelector::Primary, &frames, None, None, None, true),
            Some(0)
        );
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "primary_monitor() reported none")
    )]
    fn primary_missing_off_wayland_resolves_first() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(MonitorSelector::Primary, &frames, None, None, None, false),
            Some(0)
        );
    }

    #[test]
    fn pointer_resolves_by_containment() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(0),
                Some((2400.0, 600.0)),
                None,
                false,
            ),
            Some(1)
        );
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(0),
                Some((1600.0, 600.0)),
                None,
                false,
            ),
            Some(1)
        );
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(0),
                Some((1599.9, 600.0)),
                None,
                false,
            ),
            Some(0)
        );
    }

    #[test]
    fn pointer_outside_every_monitor_resolves_nearest() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(1),
                Some((800.0, 5000.0)),
                None,
                false,
            ),
            Some(0)
        );
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(0),
                Some((9999.0, 9999.0)),
                None,
                false,
            ),
            Some(1)
        );
    }

    #[test]
    fn pointer_missing_resolves_first_on_wayland_panics_elsewhere() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(MonitorSelector::Pointer, &frames, Some(1), None, None, true),
            Some(0)
        );
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "got no pointer position"))]
    fn pointer_missing_off_wayland_resolves_primary() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &frames,
                Some(1),
                None,
                None,
                false,
            ),
            Some(1)
        );
    }

    #[test]
    fn focused_resolves_the_focused_monitor_else_primary() {
        let frames = [LEFT, RIGHT];
        assert_eq!(
            resolve_selector(
                MonitorSelector::Focused,
                &frames,
                Some(0),
                None,
                Some(1),
                false
            ),
            Some(1)
        );
        assert_eq!(
            resolve_selector(
                MonitorSelector::Focused,
                &frames,
                Some(1),
                None,
                None,
                false
            ),
            Some(1)
        );
        assert_eq!(
            resolve_selector(
                MonitorSelector::Focused,
                &frames,
                Some(0),
                None,
                Some(9),
                false
            ),
            Some(0)
        );
    }

    #[test]
    fn zero_monitors_resolves_none() {
        assert_eq!(
            resolve_selector(
                MonitorSelector::Pointer,
                &[],
                None,
                Some((0.0, 0.0)),
                None,
                false
            ),
            None
        );
        assert_eq!(
            resolve_selector(MonitorSelector::Primary, &[], Some(0), None, None, false),
            None
        );
    }
}
