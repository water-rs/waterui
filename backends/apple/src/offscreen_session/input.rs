//! Delivering the shared input vocabulary to an `AppKit` host.

use cocoa_ui::objc2::msg_send;
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::AnyObject;
use cocoa_ui::objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSView, NSWindow};
use cocoa_ui::objc2_core_foundation::{CGPoint, CGSize};
use cocoa_ui::objc2_foundation::NSString;
use objc2_core_graphics::{CGEvent, CGScrollEventUnit};
use waterui_backend_core::input::{InputEvent, KeyState, Modifiers, PointerButton};
use waterui_core::contract_violation;

/// The press a pointer stream is in the middle of.
#[derive(Default)]
pub(super) struct PointerState {
    pressed: Option<(PointerButton, Retained<NSView>)>,
}

impl PointerState {
    /// A pointer stream with no press in progress.
    pub(super) fn new() -> Self {
        Self::default()
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Down,
    Dragged,
    Up,
}

fn flags(modifiers: Modifiers) -> NSEventModifierFlags {
    let mut flags = NSEventModifierFlags::empty();
    if modifiers.shift {
        flags |= NSEventModifierFlags::Shift;
    }
    if modifiers.control {
        flags |= NSEventModifierFlags::Control;
    }
    if modifiers.alt {
        flags |= NSEventModifierFlags::Option;
    }
    if modifiers.super_key {
        flags |= NSEventModifierFlags::Command;
    }
    flags
}

fn mouse_event(
    window: &NSWindow,
    event_type: NSEventType,
    point: CGPoint,
    timestamp: f64,
    click_count: isize,
) -> Retained<NSEvent> {
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        event_type,
        point,
        NSEventModifierFlags::empty(),
        timestamp,
        window.windowNumber(),
        None,
        0,
        click_count,
        if click_count > 0 { 1.0 } else { 0.0 },
    )
    .expect("AppKit builds a mouse event from valid parameters")
}

fn send_button(
    target: &NSView,
    window: &NSWindow,
    button: PointerButton,
    phase: Phase,
    point: CGPoint,
    timestamp: f64,
) {
    let secondary = matches!(button, PointerButton::Secondary);
    let other = !secondary && !matches!(button, PointerButton::Primary);
    let event_type = match (phase, secondary, other) {
        (Phase::Down, true, _) => NSEventType::RightMouseDown,
        (Phase::Down, _, true) => NSEventType::OtherMouseDown,
        (Phase::Down, ..) => NSEventType::LeftMouseDown,
        (Phase::Dragged, true, _) => NSEventType::RightMouseDragged,
        (Phase::Dragged, _, true) => NSEventType::OtherMouseDragged,
        (Phase::Dragged, ..) => NSEventType::LeftMouseDragged,
        (Phase::Up, true, _) => NSEventType::RightMouseUp,
        (Phase::Up, _, true) => NSEventType::OtherMouseUp,
        (Phase::Up, ..) => NSEventType::LeftMouseUp,
    };
    let event = mouse_event(window, event_type, point, timestamp, 1);
    match (phase, secondary, other) {
        (Phase::Down, true, _) => target.rightMouseDown(&event),
        (Phase::Down, _, true) => target.otherMouseDown(&event),
        (Phase::Down, ..) => target.mouseDown(&event),
        (Phase::Dragged, true, _) => target.rightMouseDragged(&event),
        (Phase::Dragged, _, true) => target.otherMouseDragged(&event),
        (Phase::Dragged, ..) => target.mouseDragged(&event),
        (Phase::Up, true, _) => target.rightMouseUp(&event),
        (Phase::Up, _, true) => target.otherMouseUp(&event),
        (Phase::Up, ..) => target.mouseUp(&event),
    }
}

/// Sends text to the first responder as typed input.
fn insert_text(window: &NSWindow, text: &str) {
    let Some(responder) = window.firstResponder() else {
        return;
    };
    let text = NSString::from_str(text);
    let responder: &AnyObject = responder.as_ref();
    // SAFETY: `insertText:` is `NSResponder`'s typed-text entry point, sent
    // on the main thread to the window's live first responder.
    let () = unsafe { msg_send![responder, insertText: &*text] };
}

/// The characters a key event carries.
fn key_characters(key: &keyboard_types::Key) -> String {
    match key {
        keyboard_types::Key::Character(text) => text.clone(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::Enter) => "\r".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::Tab) => "\t".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::Backspace) => "\u{7f}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::Escape) => "\u{1b}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::ArrowUp) => "\u{f700}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::ArrowDown) => "\u{f701}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::ArrowLeft) => "\u{f702}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::ArrowRight) => "\u{f703}".to_owned(),
        keyboard_types::Key::Named(keyboard_types::NamedKey::Delete) => "\u{f728}".to_owned(),
        keyboard_types::Key::Named(_) => String::new(),
    }
}

/// Converts `(x, y)` in `root`'s coordinates to window coordinates.
fn to_window(root: &NSView, x: f32, y: f32) -> CGPoint {
    root.convertPoint_toView(CGPoint::new(f64::from(x), f64::from(y)), None)
}

/// The deepest view under `(x, y)` in `root`'s coordinates, or `root` itself.
fn hit(root: &NSView, x: f32, y: f32) -> Retained<NSView> {
    // SAFETY: `root` lives in the session's window; reading its superview
    // only retains it for the coordinate conversion.
    let superview = unsafe { root.superview() };
    let point = root.convertPoint_toView(
        CGPoint::new(f64::from(x), f64::from(y)),
        superview.as_deref(),
    );
    root.hitTest(point).unwrap_or_else(|| Retained::from(root))
}

/// Delivers `event` to the host `root` in `window` at `timestamp` seconds.
pub(super) fn deliver(
    window: &NSWindow,
    root: &NSView,
    pointer: &mut PointerState,
    event: InputEvent,
    timestamp: f64,
) {
    match event {
        event @ (InputEvent::PointerDown { .. }
        | InputEvent::PointerMove { .. }
        | InputEvent::Moved { .. }
        | InputEvent::PointerUp { .. }
        | InputEvent::PointerCancel { .. }) => {
            deliver_pointer(window, root, pointer, event, timestamp);
        }
        InputEvent::Scroll {
            x,
            y,
            dx,
            dy,
            is_line_delta,
        } => {
            let unit = if is_line_delta {
                CGScrollEventUnit::Line
            } else {
                CGScrollEventUnit::Pixel
            };
            #[expect(
                clippy::cast_possible_truncation,
                reason = "scroll-wheel deltas are whole pixels or lines"
            )]
            let event = CGEvent::new_scroll_wheel_event2(
                None,
                unit,
                2,
                dy.round() as i32,
                dx.round() as i32,
                0,
            )
            .and_then(|event| NSEvent::eventWithCGEvent(&event))
            .expect("CoreGraphics builds a scroll-wheel event from valid parameters");
            hit(root, x, y).scrollWheel(&event);
        }
        InputEvent::TextInput { text }
        | InputEvent::KeyText { text }
        | InputEvent::Paste { text }
        | InputEvent::ImeCommit { text } => insert_text(window, &text),
        InputEvent::Key {
            logical_key,
            repeat,
            state,
            modifiers,
            ..
        } => deliver_key(window, &logical_key, repeat, state, modifiers, timestamp),
        InputEvent::Resize { width, height } => {
            let size = CGSize::new(f64::from(width), f64::from(height));
            window.setContentSize(size);
            cocoa_ui::view::set_frame(root, cocoa_ui::Rect::new(0.0, 0.0, size.width, size.height));
        }
        other => contract_violation!(
            "the Apple offscreen session cannot deliver {other:?}: AppKit offers no public way to synthesize it"
        ),
    }
}

/// Delivers a pointer `event` to the view under it, tracking the press in
/// `pointer` so drags and releases reach the view the press began on.
fn deliver_pointer(
    window: &NSWindow,
    root: &NSView,
    pointer: &mut PointerState,
    event: InputEvent,
    timestamp: f64,
) {
    match event {
        InputEvent::PointerDown { x, y, button, .. } => {
            let target = hit(root, x, y);
            send_button(
                &target,
                window,
                button,
                Phase::Down,
                to_window(root, x, y),
                timestamp,
            );
            pointer.pressed = Some((button, target));
        }
        InputEvent::PointerMove { x, y, .. } => {
            if let Some((button, target)) = &pointer.pressed {
                send_button(
                    target,
                    window,
                    *button,
                    Phase::Dragged,
                    to_window(root, x, y),
                    timestamp,
                );
            } else {
                hit(root, x, y).mouseMoved(&mouse_event(
                    window,
                    NSEventType::MouseMoved,
                    to_window(root, x, y),
                    timestamp,
                    0,
                ));
            }
        }
        InputEvent::Moved { x, y } => {
            hit(root, x, y).mouseMoved(&mouse_event(
                window,
                NSEventType::MouseMoved,
                to_window(root, x, y),
                timestamp,
                0,
            ));
        }
        InputEvent::PointerUp { x, y, button, .. } => {
            let (button, target) = pointer
                .pressed
                .take()
                .unwrap_or_else(|| (button, hit(root, x, y)));
            send_button(
                &target,
                window,
                button,
                Phase::Up,
                to_window(root, x, y),
                timestamp,
            );
        }
        InputEvent::PointerCancel { .. } => pointer.pressed = None,
        other => unreachable!("`deliver` routes only pointer events here, not {other:?}"),
    }
}

/// Builds a key event and sends it to `window`'s first responder.
fn deliver_key(
    window: &NSWindow,
    logical_key: &keyboard_types::Key,
    repeat: bool,
    state: KeyState,
    modifiers: Modifiers,
    timestamp: f64,
) {
    let characters = NSString::from_str(&key_characters(logical_key));
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        if matches!(state, KeyState::Pressed) { NSEventType::KeyDown } else { NSEventType::KeyUp },
        CGPoint::ZERO,
        flags(modifiers),
        timestamp,
        window.windowNumber(),
        None,
        &characters,
        &characters,
        repeat,
        0,
    )
    .expect("AppKit builds a key event from valid parameters");
    if let Some(responder) = window.firstResponder() {
        if matches!(state, KeyState::Pressed) {
            responder.keyDown(&event);
        } else {
            responder.keyUp(&event);
        }
    }
}

/// Resigns the window's first responder, returning whether a view other
/// than the window held focus.
pub(super) fn clear_focus(window: &NSWindow) -> bool {
    let held = window
        .firstResponder()
        .is_some_and(|responder| !core::ptr::eq::<AnyObject>(responder.as_ref(), window.as_ref()));
    window.makeFirstResponder(None);
    held
}
