//! Delivering the shared input vocabulary to a `UIKit` host.
//!
//! Touches and scrolls travel the iOS Simulator's HID path, the route a
//! real finger takes; `UIKit` has no public way to synthesize them, so a
//! build without the simulator preview's HID shim cannot deliver them.

use cocoa_ui::objc2::msg_send;
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::AnyObject;
use cocoa_ui::objc2_core_foundation::{CGPoint, CGRect, CGSize};
use cocoa_ui::objc2_foundation::NSString;
use cocoa_ui::objc2_ui_kit::{UIView, UIWindow};
use waterui_backend_core::input::InputEvent;
use waterui_core::contract_violation;

/// `UIKit` keeps no pointer state of the session's own: the HID path tracks
/// the touch.
pub(super) struct PointerState;

impl PointerState {
    /// The session's pointer state; the HID path tracks the touch.
    pub(super) const fn new() -> Self {
        Self
    }
}

/// The screen point of `(x, y)` in `root`'s coordinates.
fn screen_point(window: &UIWindow, root: &UIView, x: f32, y: f32) -> CGPoint {
    let in_window = root.convertPoint_toView(CGPoint::new(f64::from(x), f64::from(y)), None);
    window.convertPoint_toWindow(in_window, None)
}

/// Taps screen point `point`: a touch that begins and ends there.
#[cfg_attr(
    not(ios_sim_preview),
    expect(
        unused_variables,
        reason = "only the simulator preview can inject touches"
    )
)]
pub(super) fn tap(point: CGPoint) {
    #[cfg(ios_sim_preview)]
    {
        use crate::preview::ios_sim::{TouchPhase, inject_touch};
        #[expect(clippy::cast_possible_truncation, reason = "screen points fit f32")]
        let (x, y) = (point.x as f32, point.y as f32);
        inject_touch(TouchPhase::Began, x, y);
        inject_touch(TouchPhase::Ended, x, y);
    }
    #[cfg(not(ios_sim_preview))]
    contract_violation!(
        "the UIKit offscreen session can tap only through the iOS Simulator preview's HID path"
    );
}

/// The view holding first-responder status under `root`.
pub(super) fn first_responder(root: &UIView) -> Option<Retained<UIView>> {
    if root.isFirstResponder() {
        return Some(Retained::from(root));
    }
    root.subviews()
        .iter()
        .find_map(|child| first_responder(&child))
}

/// Resigns the first responder under `window`, returning whether one held
/// focus.
pub(super) fn clear_focus(window: &UIWindow) -> bool {
    let held = first_responder(window).is_some();
    window.endEditing(true);
    held
}

/// Sends text to the first responder as typed input.
pub(super) fn insert_text(root: &UIView, text: &str) {
    let Some(responder) = first_responder(root) else {
        return;
    };
    let text = NSString::from_str(text);
    let responder: &AnyObject = responder.as_ref();
    // SAFETY: `insertText:` is `UIKeyInput`'s typed-text entry point; the
    // first responder of a text-editing view adopts it.
    let () = unsafe { msg_send![responder, insertText: &*text] };
}

/// Delivers `event` to the host `root` in `window`.
pub(super) fn deliver(
    window: &UIWindow,
    root: &UIView,
    _pointer: &mut PointerState,
    event: InputEvent,
    _timestamp: f64,
) {
    match event {
        InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerMove { x, y, .. }
        | InputEvent::PointerUp { x, y, .. } => {
            #[cfg(ios_sim_preview)]
            {
                use crate::preview::ios_sim::{TouchPhase, inject_touch};
                let phase = match event {
                    InputEvent::PointerDown { .. } => TouchPhase::Began,
                    InputEvent::PointerMove { .. } => TouchPhase::Moved,
                    _ => TouchPhase::Ended,
                };
                let point = screen_point(window, root, x, y);
                #[expect(clippy::cast_possible_truncation, reason = "screen points fit f32")]
                inject_touch(phase, point.x as f32, point.y as f32);
            }
            #[cfg(not(ios_sim_preview))]
            {
                let _ = (screen_point(window, root, x, y), event);
                contract_violation!(
                    "the UIKit offscreen session can touch only through the iOS Simulator preview's HID path"
                );
            }
        }
        InputEvent::PointerCancel { .. } => {
            #[cfg(ios_sim_preview)]
            crate::preview::ios_sim::inject_touch(
                crate::preview::ios_sim::TouchPhase::Cancelled,
                0.0,
                0.0,
            );
            #[cfg(not(ios_sim_preview))]
            contract_violation!(
                "the UIKit offscreen session can touch only through the iOS Simulator preview's HID path"
            );
        }
        InputEvent::Scroll {
            x,
            y,
            dx,
            dy,
            is_line_delta,
        } => {
            // The simulator preview's line height: a line of scroll is 20
            // points, the step it already replays scenario lines at.
            let scale = if is_line_delta { 20.0 } else { 1.0 };
            let point = screen_point(window, root, x, y);
            #[cfg(ios_sim_preview)]
            #[expect(clippy::cast_possible_truncation, reason = "screen points fit f32")]
            crate::preview::ios_sim::inject_scroll(
                point.x as f32,
                point.y as f32,
                dx * scale,
                dy * scale,
            );
            #[cfg(not(ios_sim_preview))]
            {
                let _ = (point, dx * scale, dy);
                contract_violation!(
                    "the UIKit offscreen session can scroll only through the iOS Simulator preview's HID path"
                );
            }
        }
        InputEvent::TextInput { text }
        | InputEvent::KeyText { text }
        | InputEvent::Paste { text }
        | InputEvent::ImeCommit { text } => insert_text(root, &text),
        InputEvent::Resize { width, height } => {
            let size = CGSize::new(f64::from(width), f64::from(height));
            window.setFrame(CGRect::new(window.frame().origin, size));
            cocoa_ui::view::set_frame(root, cocoa_ui::Rect::new(0.0, 0.0, size.width, size.height));
        }
        other => contract_violation!(
            "the UIKit offscreen session cannot deliver {other:?}: UIKit offers no public way to synthesize it"
        ),
    }
}
