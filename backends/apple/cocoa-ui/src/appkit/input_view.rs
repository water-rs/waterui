//! The first responder for a view that takes its own input.
//!
//! An [`InputView`] sits on top of the view whose pixels host interactive
//! content — a GPU surface, a text editor — claims the pointer and the
//! keyboard, and speaks `NSTextInputClient` against the content's document, a
//! [`TextInputClient`]. Pointer, key and scroll input is translated into the
//! platform-neutral [`SurfaceEvent`] vocabulary and handed to the installed
//! handler; text input never is — the view applies it to the client's
//! document.
//!
//! # Safety
//!
//! The `unsafe` here defines an `NSView` subclass implementing
//! `NSTextInputClient` and forwards to `NSView`'s/`NSResponder`'s own
//! implementations where the protocol allows. `AppKit` calls every override on
//! the main thread; `NSTextInputContext` drives the protocol methods on the
//! same thread.

use std::cell::RefCell;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::sel;
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message as _, define_class,
    msg_send,
};
use objc2_app_kit::{
    NSEvent, NSEventPhase, NSEventType, NSMarkedClauseSegmentAttributeName, NSPasteboard,
    NSPasteboardTypeString, NSResponder, NSTextInputClient, NSTextInputContext, NSTrackingArea,
    NSTrackingAreaOptions, NSUnderlineColorAttributeName, NSUnderlineStyleAttributeName, NSView,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSPoint, NSRange,
    NSRangePointer, NSRect, NSSize, NSString, NSUInteger,
};

use crate::callback::guarded;
use waterui_contract::contract_violation;

use crate::input::{
    GesturePhase, PointerButton, ScrollPhase, ScrollUnit, SurfaceEvent, TouchKind, click_count,
    is_paste_shortcut,
};
use crate::keys;
use crate::text_input::{TextInputClient, TextInputNotifier};

/// Delivers one surface event to the content.
type EventHandler = Rc<dyn Fn(SurfaceEvent)>;

/// Queries whether the content claims a `performKeyEquivalent:` shortcut.
type KeyEquivalentHandler = Rc<dyn Fn(SurfaceEvent) -> bool>;

/// `NSNotFound` in `NSRange`'s unsigned indexing domain.
const NOT_FOUND: usize = NSNotFound.cast_unsigned();

/// The ivars of an [`InputView`].
#[derive(Default)]
pub struct InputViewIvars {
    event_handler: RefCell<Option<EventHandler>>,
    key_equivalent_handler: RefCell<Option<KeyEquivalentHandler>>,
    /// Timestamp and physical keyCode of a `performKeyEquivalent:` event that
    /// the surface handler saw and returned `false` (`Ignored`) for, so a
    /// subsequent `keyDown:` for the same unbound event does not deliver a
    /// duplicate `SurfaceEvent::Key`.
    ignored_key_equivalent: std::cell::Cell<Option<(f64, u16)>>,
    /// The document `NSTextInputClient` edits; `None` is an empty, non-editing
    /// document.
    client: RefCell<Option<Rc<dyn TextInputClient>>>,
    tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
    input_context: RefCell<Option<Retained<NSTextInputContext>>>,
    /// `AppKit` reports composition through `NSTextInputClient` callbacks that
    /// run inside `keyDown:`; the key event itself is only sent when the
    /// input method did not consume it.
    handling_key_down: std::cell::Cell<bool>,
    key_down_was_consumed: std::cell::Cell<bool>,
    /// Tracks whether `NSTextInputContext` opened a marked-text session since
    /// the last clear or commit, so `discard_marked_text` avoids resetting an
    /// already-unmarked context.
    context_has_marked_text: std::cell::Cell<bool>,
    /// The `keyDown:` event currently inside `NSTextInputContext::handleEvent:`
    /// so stream clients can emit `SurfaceEvent::Key` right before
    /// `SurfaceEvent::TextInput`.
    active_key_down: RefCell<Option<Retained<NSEvent>>>,
    /// Whether `insertText:replacementRange:` already emitted the press event
    /// for `active_key_down`.
    stream_key_emitted: std::cell::Cell<bool>,
    /// Physical keyCodes whose `keyDown:` was consumed by the text system
    /// without emitting `SurfaceEvent::Key(pressed: true)`, so `keyUp:` does
    /// not emit an orphan release.
    consumed_key_codes: RefCell<Vec<u16>>,
    /// The physical key whose Command-V press `performKeyEquivalent:` turned
    /// into a paste, until its release goes by: the shortcut is the command,
    /// so neither half of it is also a key event.
    paste_shortcut_key: std::cell::Cell<Option<u16>>,
    /// The last wheel event was `MayBegin`: fingers rest on the trackpad
    /// and no gesture has begun, so a `Cancelled` that follows ends nothing
    /// the content was told of.
    scroll_may_begin: std::cell::Cell<bool>,
    /// The most recent primary `mouseDown:` event, retained until `mouseUp:` so
    /// a renderer-driven `.window_drag_region()` can start an interactive
    /// `NSWindow.performWindowDrag(with:)` move during the same pointer press.
    last_primary_mouse_down: RefCell<Option<Retained<NSEvent>>>,
}

impl fmt::Debug for InputViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputViewIvars")
            .field("event_handler", &self.event_handler.borrow().is_some())
            .field("client", &self.client.borrow().is_some())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `NSView` asks a subclass to initialize through its designated
    // initializer, which `InputView::new` does, and the class does not
    // implement `Drop`.
    #[unsafe(super(NSView))]
    #[name = "CocoaUiInputView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = InputViewIvars]
    #[derive(Debug)]
    /// A view that claims keyboard, IME and pointer input for the content
    /// beneath it.
    ///
    /// Its coordinates are flipped — the origin is the top-left corner — so
    /// surface-local points need no mirroring.
    pub struct InputView;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSView` subclass.
    unsafe impl NSObjectProtocol for InputView {}

    // SAFETY: `NSTextInputClient`'s required methods are implemented with
    // their declared signatures; the document is the installed client's.
    unsafe impl NSTextInputClient for InputView {
        // SAFETY: `string` is whatever text representation AppKit delivers —
        // a string or an attributed string.
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insert_text_replacement_range(&self, string: &AnyObject, replacement_range: NSRange) {
            guarded("InputView insertText:", || {
                let Some(client) = self.editing_client() else {
                    return;
                };
                let text = plain_text(string);
                let explicit = clamp_ns_range(replacement_range, client.len());
                let marked = client.marked_range();
                if text.is_empty() {
                    if let Some(range) = explicit.or(marked) {
                        self.ivars().context_has_marked_text.set(false);
                        if self.ivars().handling_key_down.get() {
                            self.ivars().key_down_was_consumed.set(true);
                        }
                        client.replace(range, "");
                    }
                    return;
                }
                if marked.is_some() {
                    self.ivars().context_has_marked_text.set(false);
                }
                if self.ivars().handling_key_down.get() {
                    self.ivars().key_down_was_consumed.set(true);
                    if !client.owns_document()
                        && marked.is_none()
                        && explicit.is_none()
                        && let Some(key_event) = self.ivars().active_key_down.borrow_mut().take()
                    {
                        self.send_key(&key_event, true, keys::surface_code(&key_event));
                        self.ivars().stream_key_emitted.set(true);
                    }
                }
                let range = explicit.or(marked).unwrap_or_else(|| client.selection());
                client.replace(range, &text);
            });
        }

        // SAFETY: `doCommandBySelector:` is `NSTextInputClient`'s editing-command
        // hook; `selector` is whatever selector `NSTextInputContext` dispatches.
        #[unsafe(method(doCommandBySelector:))]
        unsafe fn do_command_by_selector(&self, selector: objc2::runtime::Sel) {
            guarded("InputView doCommandBySelector:", || {
                let Some(client) = self.editing_client() else {
                    return;
                };
                let owns_doc_or_marked =
                    client.owns_document() || client.marked_range().is_some();
                let handled = if owns_doc_or_marked && selector == sel!(deleteBackward:) {
                    client.delete_backward();
                    true
                } else if owns_doc_or_marked && selector == sel!(deleteForward:) {
                    client.delete_forward();
                    true
                } else if owns_doc_or_marked
                    && (selector == sel!(insertNewline:)
                        || selector == sel!(insertNewlineIgnoringFieldEditor:)
                        || selector == sel!(insertLineBreak:))
                {
                    client.perform_return();
                    true
                } else if selector == sel!(cancelOperation:) {
                    client.marked_range().is_some_and(|marked| {
                        client.replace(marked, "");
                        true
                    })
                } else {
                    false
                };
                if handled {
                    self.ivars()
                        .context_has_marked_text
                        .set(self.has_marked_text());
                    if self.ivars().handling_key_down.get() {
                        self.ivars().key_down_was_consumed.set(true);
                    }
                }
            });
        }

        // SAFETY: `string` is whatever text representation AppKit delivers.
        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn set_marked_text_selected_range_replacement_range(
            &self,
            string: &AnyObject,
            selected_range: NSRange,
            replacement_range: NSRange,
        ) {
            guarded("InputView setMarkedText:", || {
                let Some(client) = self.editing_client() else {
                    return;
                };
                if self.ivars().handling_key_down.get() {
                    self.ivars().key_down_was_consumed.set(true);
                }
                let text = plain_text(string);
                let explicit = clamp_ns_range(replacement_range, client.len());
                let marked = client.marked_range();
                if text.is_empty() {
                    self.ivars().context_has_marked_text.set(false);
                    // AppKit clears the pre-edit with empty marked text; that
                    // abandons the session rather than committing it.
                    if let Some(replacement) = explicit {
                        if marked.as_ref().is_some_and(|marked| *marked != replacement) {
                            client.unmark_text();
                        }
                        client.replace(replacement, "");
                    } else if let Some(marked) = marked {
                        client.replace(marked, "");
                    }
                    return;
                }
                self.ivars().context_has_marked_text.set(true);
                let utf16_len = text.encode_utf16().count();
                let selected = if selected_range.location == NOT_FOUND {
                    utf16_len..utf16_len
                } else {
                    let start = selected_range.location.min(utf16_len);
                    let end = selected_range
                        .location
                        .saturating_add(selected_range.length)
                        .min(utf16_len);
                    start..end
                };
                if let Some(replacement) = explicit
                    && marked.as_ref() != Some(&replacement)
                {
                    if marked.is_some() {
                        client.unmark_text();
                    }
                    client.set_selection(replacement);
                }
                client.set_marked_text(&text, selected);
            });
        }

        // SAFETY: plain call.
        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            guarded("InputView unmarkText", || self.unmark_document());
        }

        // SAFETY: plain state read.
        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            guarded("InputView selectedRange", || {
                self.editing_client()
                    .map_or(NSRange::new(NOT_FOUND, 0), |client| {
                        to_ns_range(client.selection())
                    })
            })
        }

        // SAFETY: plain state read; the marked range is measured in UTF-16
        // code units as the protocol requires.
        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            guarded("InputView markedRange", || {
                self.editing_client()
                    .and_then(|client| client.marked_range())
                    .map_or(NSRange::new(NOT_FOUND, 0), to_ns_range)
            })
        }

        // SAFETY: plain state read.
        #[unsafe(method(hasMarkedText))]
        fn has_marked_text_impl(&self) -> bool {
            guarded("InputView hasMarkedText", || self.has_marked_text())
        }

        // SAFETY: `actual_range` is AppKit's out-pointer, valid or null for
        // this call.
        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributed_substring_for_proposed_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            guarded("InputView attributedSubstringForProposedRange:", || {
                let Some(client) = self.editing_client() else {
                    if !actual_range.is_null() {
                        // SAFETY: caller guarantees `actual_range` is null or valid for writes.
                        unsafe { *actual_range = NSRange::new(NOT_FOUND, 0) };
                    }
                    return None;
                };
                let Some(clamped) = clamp_ns_range(range, client.len()).filter(|r| !r.is_empty())
                else {
                    if !actual_range.is_null() {
                        // SAFETY: caller guarantees `actual_range` is null or valid for writes.
                        unsafe { *actual_range = NSRange::new(NOT_FOUND, 0) };
                    }
                    return None;
                };
                if !actual_range.is_null() {
                    // SAFETY: caller guarantees `actual_range` is null or valid for writes.
                    unsafe { *actual_range = to_ns_range(clamped.clone()) };
                }
                let text = client.text(clamped);
                Some(NSAttributedString::initWithString(
                    NSAttributedString::alloc(),
                    &NSString::from_str(&text),
                ))
            })
        }

        // SAFETY: returns an array of attributed-string key constants.
        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            // SAFETY: the attribute-name statics are system constants.
            let keys = unsafe {
                [
                    NSUnderlineStyleAttributeName,
                    NSUnderlineColorAttributeName,
                    NSMarkedClauseSegmentAttributeName,
                ]
            };
            NSArray::from_slice(&keys)
        }

        // SAFETY: `actual_range` is AppKit's out-pointer, valid or null for
        // this call; the client answers in this flipped view's own coordinates
        // (top-left origin, y down), and `convertRect:toView:nil` converts to
        // window coordinates before `convertRectToScreen:`.
        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn first_rect_for_character_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> NSRect {
            guarded("InputView firstRectForCharacterRange:", || {
                let Some(client) = self.editing_client() else {
                    if !actual_range.is_null() {
                        // SAFETY: caller guarantees `actual_range` is null or valid for writes.
                        unsafe { *actual_range = NSRange::new(NOT_FOUND, 0) };
                    }
                    return NSRect::ZERO;
                };
                let len = client.len();
                let clamped = clamp_ns_range(range, len).unwrap_or_else(|| {
                    let selection = client.selection();
                    selection.start.min(len)..selection.end.min(len)
                });
                if !actual_range.is_null() {
                    // SAFETY: caller guarantees `actual_range` is null or valid for writes.
                    unsafe { *actual_range = to_ns_range(clamped.clone()) };
                }
                let Some(window) = self.window() else {
                    return NSRect::ZERO;
                };
                let rect = if clamped.is_empty() {
                    client.caret_rect(clamped.start)
                } else {
                    client.first_rect(clamped)
                };
                let local = NSRect::new(
                    NSPoint::new(rect.origin.x, rect.origin.y),
                    NSSize::new(rect.size.width, rect.size.height),
                );
                window.convertRectToScreen(self.convertRect_toView(local, None))
            })
        }

        // SAFETY: `point` is in screen coordinates; converting through the
        // window into this flipped view yields the client's logical space.
        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, point: NSPoint) -> NSUInteger {
            guarded("InputView characterIndexForPoint:", || {
                let Some(client) = self.editing_client() else {
                    return NOT_FOUND;
                };
                let Some(window) = self.window() else {
                    return NOT_FOUND;
                };
                let window_point = window.convertPointFromScreen(point);
                let local = self.convertPoint_fromView(window_point, None);
                client
                    .closest_offset(kurbo::Point::new(local.x, local.y))
                    .min(client.len())
            })
        }
    }

    impl InputView {
        // SAFETY: see the module safety note.
        #[unsafe(method(isFlipped))]
        fn is_flipped_override(&self) -> bool {
            true
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder_override(&self) -> bool {
            true
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(inputContext))]
        fn input_context_override(&self) -> Option<Retained<NSTextInputContext>> {
            self.ivars().input_context.borrow().clone()
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder_override(&self) -> bool {
            // SAFETY: forwards to `NSResponder`'s `becomeFirstResponder`.
            let accepted: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            if accepted {
                if self.window().is_some_and(|window| window.isKeyWindow())
                    && let Some(context) = self.input_context()
                {
                    context.activate();
                }
                self.emit(SurfaceEvent::Focus(true));
            }
            accepted
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder_override(&self) -> bool {
            // SAFETY: forwards to `NSResponder`'s `resignFirstResponder`.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                self.ivars().consumed_key_codes.borrow_mut().clear();
                if let Some(context) = self.input_context()
                    && NSTextInputContext::currentInputContext(self.mtm()).is_some_and(|current| {
                        std::ptr::addr_eq(&raw const *current, &raw const *context)
                    })
                {
                    context.deactivate();
                }
                self.emit(SurfaceEvent::Focus(false));
            }
            resigned
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse_override(&self, event: Option<&NSEvent>) -> bool {
            let _ = event;
            true
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas_override(&self) {
            guarded("InputView updateTrackingAreas", || {
                if let Some(area) = self.ivars().tracking_area.borrow_mut().take() {
                    self.removeTrackingArea(&area);
                }
                // SAFETY: `initWithRect:options:owner:userInfo:` retains its
                // owner argument; the tracking area is dropped with the view.
                // SAFETY: see the module safety note.
                let area = unsafe {
                    NSTrackingArea::initWithRect_options_owner_userInfo(
                        NSTrackingArea::alloc(),
                        NSRect::ZERO,
                        NSTrackingAreaOptions::ActiveAlways
                            | NSTrackingAreaOptions::InVisibleRect
                            | NSTrackingAreaOptions::MouseEnteredAndExited
                            | NSTrackingAreaOptions::MouseMoved,
                        Some(self.as_ref()),
                        None,
                    )
                };
                self.addTrackingArea(&area);
                self.ivars().tracking_area.replace(Some(area));
                // SAFETY: see the module safety note.
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.send_pointer_move(event);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            guarded("InputView mouseExited:", || {
                self.emit(SurfaceEvent::Hover {
                    position: None,
                    kind: TouchKind::IndirectPointer,
                });
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(magnifyWithEvent:))]
        fn magnify_with_event(&self, event: &NSEvent) {
            guarded("InputView magnifyWithEvent:", || {
                let Some(phase) = gesture_phase(event.phase()) else {
                    return;
                };
                let position = self.local_point(event);
                self.send_modifiers(event);
                self.emit(SurfaceEvent::Magnification {
                    position,
                    delta: event.magnification(),
                    phase,
                });
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(rotateWithEvent:))]
        fn rotate_with_event(&self, event: &NSEvent) {
            guarded("InputView rotateWithEvent:", || {
                let Some(phase) = gesture_phase(event.phase()) else {
                    return;
                };
                let position = self.local_point(event);
                self.send_modifiers(event);
                // `NSEvent.rotation` is in degrees, counter-clockwise positive;
                // `SurfaceEvent::Rotation` is in radians, clockwise positive.
                self.emit(SurfaceEvent::Rotation {
                    position,
                    delta: -f64::from(event.rotation()).to_radians(),
                    phase,
                });
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer_move(event);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer_move(event);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer_move(event);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.ivars()
                .last_primary_mouse_down
                .replace(Some(event.retain()));
            self.claim_first_responder();
            self.send_pointer_button(event, true, PointerButton::Primary);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.ivars().last_primary_mouse_down.replace(None);
            self.send_pointer_button(event, false, PointerButton::Primary);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.claim_first_responder();
            self.send_pointer_button(event, true, PointerButton::Secondary);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.send_pointer_button(event, false, PointerButton::Secondary);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            let Some(button) = extra_button(event.buttonNumber()) else {
                return;
            };
            self.claim_first_responder();
            self.send_pointer_button(event, true, button);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            let Some(button) = extra_button(event.buttonNumber()) else {
                return;
            };
            self.send_pointer_button(event, false, button);
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            guarded("InputView scrollWheel:", || {
                let contact = event.phase();
                let resting = self
                    .ivars()
                    .scroll_may_begin
                    .replace(contact == NSEventPhase::MayBegin);
                if resting && contact == NSEventPhase::Cancelled {
                    // Fingers rested and lifted without scrolling: the
                    // gesture never began, so it has nothing to cancel.
                    return;
                }
                let Some(phase) = scroll_phase(contact, event.momentumPhase()) else {
                    // `MayBegin`: fingers rest on the trackpad and nothing
                    // has scrolled; the gesture starts with its `Began`.
                    return;
                };
                let position = self.local_point(event);
                self.send_modifiers(event);
                // A trackpad glide reports precise deltas already in points;
                // a wheel notch reports lines.
                let precise = event.hasPreciseScrollingDeltas();
                self.emit(SurfaceEvent::Scroll {
                    position,
                    // NSEvent deltas are positive for content moving right/down;
                    // SurfaceEvent uses W3C's opposite sign.
                    delta_x: -event.scrollingDeltaX(),
                    delta_y: -event.scrollingDeltaY(),
                    unit: if precise { ScrollUnit::Pixel } else { ScrollUnit::Line },
                    phase,
                });
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            guarded("InputView flagsChanged:", || {
                self.send_modifiers(event);
                // A modifier key is also a key: its own press and release
                // cross as key events so a view can see, say, a bare Command
                // tap. `FlagsChanged` events do not implement `isARepeat` or
                // `characters*`, so resolve the key from its virtual keycode.
                let key_code = event.keyCode();
                let Some(key) = keys::modifier_key_for_keycode(key_code) else {
                    return;
                };
                let code = keys::surface_code(event);
                if code == keyboard_types::Code::Unidentified {
                    return;
                }
                self.emit(SurfaceEvent::Key {
                    pressed: keys::modifier_is_pressed(event, key_code),
                    key,
                    code,
                    modifiers: keys::surface_modifiers(event.modifierFlags()),
                    repeat: false,
                });
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            guarded("InputView keyDown:", || {
                // A release that never arrived for the last paste shortcut
                // (AppKit withholds a key's release while Command is down
                // in some flows) must not swallow a later, unrelated one.
                self.ivars().paste_shortcut_key.set(None);
                let already_sent_in_key_equivalent = self
                    .ivars()
                    .ignored_key_equivalent
                    .take()
                    .is_some_and(|(ts, code)| {
                        ts.to_bits() == event.timestamp().to_bits() && code == event.keyCode()
                    });
                // While no editor is focused, every hardware key reaches the
                // content directly as a `Key` event instead of the text system.
                if self.editing_client().is_none() {
                    if !already_sent_in_key_equivalent {
                        self.send_key(event, true, keys::surface_code(event));
                    }
                    return;
                }
                // The input method sees the key first: a composing keystroke
                // belongs to the composition session, not to the view as a
                // key event.
                self.ivars().handling_key_down.set(true);
                self.ivars().key_down_was_consumed.set(false);
                self.ivars().stream_key_emitted.set(false);
                self.ivars().active_key_down.replace(Some(event.retain()));
                let had_marked_text = self.has_marked_text();
                if let Some(context) = self.input_context() {
                    context.handleEvent(event);
                }
                self.ivars().active_key_down.borrow_mut().take();
                self.ivars().handling_key_down.set(false);
                let key_code = event.keyCode();
                if !self.ivars().key_down_was_consumed.get()
                    && !had_marked_text
                    && !self.has_marked_text()
                {
                    self.ivars()
                        .consumed_key_codes
                        .borrow_mut()
                        .retain(|&code| code != key_code);
                    if !already_sent_in_key_equivalent {
                        self.send_key(event, true, keys::surface_code(event));
                    }
                } else if self.ivars().stream_key_emitted.get() {
                    self.ivars()
                        .consumed_key_codes
                        .borrow_mut()
                        .retain(|&code| code != key_code);
                } else {
                    let mut consumed = self.ivars().consumed_key_codes.borrow_mut();
                    if !consumed.contains(&key_code) {
                        consumed.push(key_code);
                    }
                }
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            if self.ivars().paste_shortcut_key.get() == Some(event.keyCode()) {
                self.ivars().paste_shortcut_key.set(None);
                return;
            }
            let consumed_pos = self
                .ivars()
                .consumed_key_codes
                .borrow()
                .iter()
                .position(|&code| code == event.keyCode());
            if let Some(pos) = consumed_pos {
                self.ivars().consumed_key_codes.borrow_mut().swap_remove(pos);
                return;
            }
            self.send_key(event, false, keys::surface_code(event));
        }

        // SAFETY: `performKeyEquivalent:` is an `NSView` method `AppKit`
        // sends down the key window's view hierarchy before the main menu
        // sees the event; the unhandled case forwards to `NSView`.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            guarded("InputView performKeyEquivalent:", || {
                if self.handle_key_equivalent(event) {
                    return true;
                }
                if self.is_paste_shortcut(event) {
                    // The shortcut is the paste command whether or not the
                    // application has a Paste menu item to receive it, and
                    // whether or not the pasteboard has text to hand over.
                    self.ivars().paste_shortcut_key.set(Some(event.keyCode()));
                    self.send_paste();
                    return true;
                }
                // SAFETY: forwards the unhandled event to `NSView`.
                unsafe { msg_send![super(self), performKeyEquivalent: event] }
            })
        }

        // SAFETY: `paste:` is the `NSResponder` action the Edit menu's Paste
        // sends down the responder chain; `sender` is unused.
        #[unsafe(method(paste:))]
        fn paste(&self, sender: Option<&AnyObject>) {
            let _ = sender;
            guarded("InputView paste:", || self.send_paste());
        }

        // SAFETY: `validateMenuItem:` is the `NSMenuItemValidation` hook the
        // menu asks the action's target; `item` is the menu item.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &objc2_app_kit::NSMenuItem) -> bool {
            self.validates(item.action())
        }

        // SAFETY: `validateUserInterfaceItem:` is the generic validation hook
        // toolbar items and other validated controls ask; `item` adopts
        // `NSValidatedUserInterfaceItem`, whose `action` it reads.
        #[unsafe(method(validateUserInterfaceItem:))]
        fn validate_user_interface_item(&self, item: &AnyObject) -> bool {
            // SAFETY: `action` is `NSValidatedUserInterfaceItem`'s required
            // getter.
            let action: Option<objc2::runtime::Sel> = unsafe { msg_send![item, action] };
            self.validates(action)
        }
    }
);

/// The plain text inside a text-input argument: a string, or the characters
/// of an attributed string.
fn plain_text(value: &AnyObject) -> String {
    if let Some(attributed) = value.downcast_ref::<NSAttributedString>() {
        return attributed.string().to_string();
    }
    value.downcast_ref::<NSString>().map_or_else(
        || {
            contract_violation!(
                "AppKit supplied unsupported text input {value:?}; it is read as empty"
            );
            String::new()
        },
        std::string::ToString::to_string,
    )
}

/// Converts a UTF-16 document range into an `NSRange`.
fn to_ns_range(range: Range<usize>) -> NSRange {
    let start = range.start.min(range.end);
    let end = range.start.max(range.end);
    NSRange::new(start, end - start)
}

/// Clamps an `NSRange` into `0..=len`, returning `None` when `location` is
/// `NSNotFound`.
fn clamp_ns_range(range: NSRange, len: usize) -> Option<Range<usize>> {
    if range.location == NOT_FOUND {
        return None;
    }
    let start = range.location.min(len);
    let end = range.location.saturating_add(range.length).min(len);
    Some(start..end)
}

/// The text on the general pasteboard, if it holds any.
fn pasteboard_text() -> Option<String> {
    // SAFETY: `NSPasteboardTypeString` is a system constant.
    let kind = unsafe { NSPasteboardTypeString };
    NSPasteboard::generalPasteboard()
        .stringForType(kind)
        .map(|text| text.to_string())
}

/// The scroll phase a wheel event reports, or `None` for the event that
/// carries no scroll.
///
/// `AppKit` reports the fingers' part of a gesture in `phase` and the
/// inertia after lift-off in `momentumPhase`; an event with neither — a
/// wheel notch, or a precise device with no gesture — is complete on its own.
/// `Stationary` is a gesture continuing with no movement, so it is `Moved`
/// with a zero delta. `MayBegin` is the fingers touching down before any
/// scroll: the gesture has not begun, so it is no event.
///
/// A phase value that is none of `AppKit`'s documented ones breaks the
/// contract: it is reported and read as no phase.
fn gesture_phase(phase: NSEventPhase) -> Option<GesturePhase> {
    match phase {
        NSEventPhase::Began => Some(GesturePhase::Began),
        NSEventPhase::Changed | NSEventPhase::Stationary => Some(GesturePhase::Changed),
        NSEventPhase::Ended => Some(GesturePhase::Ended),
        NSEventPhase::Cancelled => Some(GesturePhase::Cancelled),
        NSEventPhase::MayBegin | NSEventPhase::None => None,
        other => {
            contract_violation!(
                "AppKit reported an unknown gesture event phase {other:?}; it is ignored"
            );
            None
        }
    }
}

fn scroll_phase(phase: NSEventPhase, momentum: NSEventPhase) -> Option<ScrollPhase> {
    if momentum != NSEventPhase::None {
        gesture_phase(momentum).map(ScrollPhase::Momentum)
    } else if phase != NSEventPhase::None {
        gesture_phase(phase).map(ScrollPhase::Contact)
    } else {
        Some(ScrollPhase::Discrete)
    }
}

/// `AppKit`'s button numbers past the primary/secondary pair.
///
/// The W3C vocabulary names five buttons; anything past forward has no
/// neutral meaning and is not delivered rather than being reported as a
/// button a view would misread.
const fn extra_button(number: isize) -> Option<PointerButton> {
    match number {
        2 => Some(PointerButton::Middle),
        3 => Some(PointerButton::Back),
        4 => Some(PointerButton::Forward),
        _ => None,
    }
}

impl InputView {
    /// An input responder, forwarding every surface event to the installed
    /// handler.
    ///
    /// The content's own view places it on top of its pixels — covering the
    /// same frame — so hits land here while the content keeps rendering.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(InputViewIvars::default());
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        let context = NSTextInputContext::initWithClient(
            NSTextInputContext::alloc(mtm),
            objc2::runtime::ProtocolObject::from_ref(&*view),
        );
        view.ivars().input_context.replace(Some(context));
        view
    }

    /// Installs `handler` as the receiver of every surface event.
    pub fn set_event_handler(&self, handler: impl Fn(SurfaceEvent) + 'static) {
        self.ivars().event_handler.replace(Some(Rc::new(handler)));
    }

    /// Installs `handler` to decide whether a `performKeyEquivalent:` shortcut
    /// aimed at this focused view is consumed by the content (`true`) or left
    /// for `AppKit`'s paste fallback and main menu (`false`).
    pub fn set_key_equivalent_handler(&self, handler: impl Fn(SurfaceEvent) -> bool + 'static) {
        self.ivars()
            .key_equivalent_handler
            .replace(Some(Rc::new(handler)));
    }

    /// Installs `client` as the document `NSTextInputClient` edits, replacing
    /// any previous one.
    pub fn set_text_input_client(&self, client: Rc<dyn TextInputClient>) {
        self.ivars().client.replace(Some(client));
    }

    /// Removes the installed document; the view then reports an empty,
    /// non-editing one.
    pub fn clear_text_input_client(&self) {
        self.ivars().client.replace(None);
    }

    /// Starts an interactive native window move using the active primary
    /// `mouseDown:` event (or `NSApplication.currentEvent` if available).
    pub fn perform_window_drag(&self) {
        let Some(window) = self.window() else {
            return;
        };
        let event = self
            .ivars()
            .last_primary_mouse_down
            .borrow()
            .clone()
            .or_else(|| {
                let mtm = MainThreadMarker::from(self);
                objc2_app_kit::NSApplication::sharedApplication(mtm).currentEvent()
            });
        if let Some(event) = event {
            window.performWindowDragWithEvent(&event);
        }
    }

    /// The handle the content announces its own document changes through.
    #[must_use]
    pub fn text_input_notifier(&self) -> TextInputNotifier {
        TextInputNotifier::new(Weak::new(self))
    }

    /// Tells `AppKit`'s input context that character positions moved.
    pub(crate) fn invalidate_character_coordinates(&self) {
        if let Some(context) = self.input_context() {
            context.invalidateCharacterCoordinates();
        }
    }

    /// Discards the input context's marked-text session, unmarks any remaining
    /// composition on the client, and invalidates character coordinates.
    pub(crate) fn discard_marked_text(&self) {
        let should_discard =
            self.ivars().context_has_marked_text.replace(false) || self.has_marked_text();
        if should_discard && let Some(context) = self.input_context() {
            let reactivate = NSTextInputContext::currentInputContext(self.mtm())
                .is_some_and(|current| std::ptr::addr_eq(&raw const *current, &raw const *context))
                || self.window().is_none_or(|window| {
                    window.firstResponder().is_some_and(|responder| {
                        std::ptr::addr_eq(&raw const *responder, &raw const *self)
                    })
                });
            context.discardMarkedText();
            if reactivate {
                context.activate();
            }
        }
        self.unmark_document();
        self.invalidate_character_coordinates();
    }

    /// Commits the client's marked text, if any.
    pub(crate) fn unmark_document(&self) {
        self.ivars().context_has_marked_text.set(false);
        if let Some(client) = self.client()
            && client.marked_range().is_some()
        {
            client.unmark_text();
        }
    }

    fn client(&self) -> Option<Rc<dyn TextInputClient>> {
        self.ivars().client.borrow().clone()
    }

    fn editing_client(&self) -> Option<Rc<dyn TextInputClient>> {
        self.client().filter(|client| client.is_editing())
    }

    fn input_context(&self) -> Option<Retained<NSTextInputContext>> {
        self.ivars().input_context.borrow().clone()
    }

    fn emit(&self, event: SurfaceEvent) {
        let handler = self.ivars().event_handler.borrow().clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    fn has_marked_text(&self) -> bool {
        self.editing_client()
            .and_then(|client| client.marked_range())
            .is_some()
    }

    /// The event position in logical, surface-local points with y growing
    /// down. `InputView` overrides `isFlipped` to `true`, so
    /// `convertPoint:fromView:nil` already delivers top-left-origin points.
    fn local_point(&self, event: &NSEvent) -> kurbo::Point {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        kurbo::Point::new(point.x, point.y)
    }

    fn send_pointer_move(&self, event: &NSEvent) {
        let position = self.local_point(event);
        self.send_modifiers(event);
        self.emit(SurfaceEvent::PointerMove { position });
    }

    /// `NSEvent.clickCount` is the press's count on a mouse-down and the
    /// count of the press it ends on a mouse-up.
    fn send_pointer_button(&self, event: &NSEvent, pressed: bool, button: PointerButton) {
        let position = self.local_point(event);
        self.send_modifiers(event);
        self.emit(SurfaceEvent::PointerButton {
            pressed,
            button,
            position,
            click_count: click_count(event.clickCount().max(0).unsigned_abs()),
        });
    }

    fn is_first_responder(&self) -> bool {
        self.window()
            .and_then(|window| window.firstResponder())
            .is_some_and(|responder| std::ptr::addr_eq(&raw const *responder, &raw const *self))
    }

    fn handle_key_equivalent(&self, event: &NSEvent) -> bool {
        if !self.is_first_responder() || event.r#type() != NSEventType::KeyDown {
            return false;
        }
        let handler = self.ivars().key_equivalent_handler.borrow().clone();
        let Some(handler) = handler else {
            return false;
        };
        let code = keys::surface_code(event);
        let key_event = SurfaceEvent::Key {
            pressed: true,
            key: keys::surface_key(event, code),
            code,
            modifiers: keys::surface_modifiers(event.modifierFlags()),
            repeat: event.isARepeat(),
        };
        if handler(key_event) {
            self.ivars().ignored_key_equivalent.set(None);
            return true;
        }
        self.ivars()
            .ignored_key_equivalent
            .set(Some((event.timestamp(), event.keyCode())));
        false
    }

    /// Whether `event` is the platform paste shortcut aimed at this focused
    /// view: Command-V with no other chord modifier.
    fn is_paste_shortcut(&self, event: &NSEvent) -> bool {
        self.is_first_responder()
            && event.r#type() == NSEventType::KeyDown
            && is_paste_shortcut(
                keys::surface_modifiers(event.modifierFlags()),
                &keys::surface_key(event, keys::surface_code(event)),
            )
    }

    /// Delivers the pasteboard's text as a paste, when it has any.
    fn send_paste(&self) {
        if let Some(text) = pasteboard_text() {
            self.emit(SurfaceEvent::Paste(text));
        }
    }

    /// Whether the menu or toolbar item bound to `action` is enabled for
    /// this view: Paste only while the pasteboard has text, any other
    /// action the view responds to as `AppKit`'s default does.
    fn validates(&self, action: Option<objc2::runtime::Sel>) -> bool {
        action.is_some_and(|action| {
            if action == sel!(paste:) {
                pasteboard_text().is_some()
            } else {
                self.respondsToSelector(action)
            }
        })
    }

    /// Publishes the chord an event carries before the event itself.
    ///
    /// The neutral vocabulary reports modifiers when they change; `AppKit`
    /// reports them on every event, so this keeps the view's chord current
    /// without the view having to read it off each event.
    fn send_modifiers(&self, event: &NSEvent) {
        self.emit(SurfaceEvent::Modifiers(keys::surface_modifiers(
            event.modifierFlags(),
        )));
    }

    fn send_key(&self, event: &NSEvent, pressed: bool, code: keyboard_types::Code) {
        let repeat = pressed
            && matches!(event.r#type(), NSEventType::KeyDown | NSEventType::KeyUp)
            && event.isARepeat();
        self.emit(SurfaceEvent::Key {
            pressed,
            key: keys::surface_key(event, code),
            code,
            modifiers: keys::surface_modifiers(event.modifierFlags()),
            repeat,
        });
    }

    fn claim_first_responder(&self) {
        if let Some(window) = self.window() {
            let this: &NSResponder = self;
            window.makeFirstResponder(Some(this));
        }
    }
}

impl crate::teardown::HandlerSlots for InputView {
    /// Drops every installed handler — the release boundary of the view's
    /// owner, which reaches it through a [`crate::HandlerTeardown`] guard
    /// the owner keeps.
    ///
    /// Each slot answers `None` afterwards, so a callback `AppKit` delivers
    /// to this view does nothing by construction rather than reaching state
    /// the owner released, and the handlers no longer keep that state alive:
    /// event handler and text input client.
    fn clear_handlers(&self) {
        let ivars = self.ivars();
        ivars.event_handler.replace(None);
        ivars.key_equivalent_handler.replace(None);
        ivars.ignored_key_equivalent.set(None);
        ivars.client.replace(None);
        ivars.active_key_down.replace(None);
        ivars.consumed_key_codes.borrow_mut().clear();
        ivars.context_has_marked_text.set(false);
    }
}

#[cfg(test)]
mod tests {
    use objc2_app_kit::NSEventPhase;

    use super::scroll_phase;
    use crate::input::{GesturePhase, ScrollPhase};

    #[test]
    fn a_wheel_notch_is_discrete() {
        assert_eq!(
            scroll_phase(NSEventPhase::None, NSEventPhase::None),
            Some(ScrollPhase::Discrete)
        );
    }

    #[test]
    fn fingers_on_the_trackpad_are_contact() {
        let contact = |phase| scroll_phase(phase, NSEventPhase::None);
        assert_eq!(
            contact(NSEventPhase::Began),
            Some(ScrollPhase::Contact(GesturePhase::Began))
        );
        assert_eq!(
            contact(NSEventPhase::Changed),
            Some(ScrollPhase::Contact(GesturePhase::Changed))
        );
        assert_eq!(
            contact(NSEventPhase::Stationary),
            Some(ScrollPhase::Contact(GesturePhase::Changed))
        );
        assert_eq!(
            contact(NSEventPhase::Ended),
            Some(ScrollPhase::Contact(GesturePhase::Ended))
        );
        assert_eq!(
            contact(NSEventPhase::Cancelled),
            Some(ScrollPhase::Contact(GesturePhase::Cancelled))
        );
    }

    #[test]
    fn inertia_after_lift_off_is_momentum() {
        let momentum = |phase| scroll_phase(NSEventPhase::None, phase);
        assert_eq!(
            momentum(NSEventPhase::Began),
            Some(ScrollPhase::Momentum(GesturePhase::Began))
        );
        assert_eq!(
            momentum(NSEventPhase::Changed),
            Some(ScrollPhase::Momentum(GesturePhase::Changed))
        );
        assert_eq!(
            momentum(NSEventPhase::Ended),
            Some(ScrollPhase::Momentum(GesturePhase::Ended))
        );
    }

    #[test]
    fn resting_fingers_have_not_begun_a_scroll() {
        assert_eq!(
            scroll_phase(NSEventPhase::MayBegin, NSEventPhase::None),
            None
        );
    }
}
