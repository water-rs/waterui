//! `AppKit` cases — real `AppKit` objects built through the public API on
//! the real main thread.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use cocoa_ui::appkit::input_view::InputView;
use cocoa_ui::appkit::{HostView, Label, TextField, Window, WindowLevel, WindowStyle};
use cocoa_ui::input::{PointerButton, SurfaceEvent};
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::Bool;
use cocoa_ui::objc2::{AllocAnyThread, msg_send, sel};
use cocoa_ui::objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSEventType, NSMenuItem, NSTextInputClient, NSView,
};
use cocoa_ui::objc2_foundation::{
    NSArray, NSAttributedString, NSNotFound, NSPoint, NSRange, NSRect, NSString,
};
use cocoa_ui::text_input::{TextInputClient, TextInputTraits};
use cocoa_ui::{Point, Rect, Size};
use libtest_mimic::Trial;

use crate::harness::marker;

// `CGScrollPhase` and `CGMomentumScrollPhase` values; `NSEvent` turns them
// into its own `NSEventPhase` bits.
const BEGAN: i64 = 1;
const CHANGED: i64 = 2;
const ENDED: i64 = 4;
const CANCELLED: i64 = 8;
const MAY_BEGIN: i64 = 128;
const MOMENTUM_BEGIN: i64 = 1;
const MOMENTUM_CONTINUE: i64 = 2;
const MOMENTUM_END: i64 = 3;

/// The virtual key codes of `V` and `C`.
const V: u16 = 9;
const C: u16 = 8;

/// The suite's `AppKit` cases, named after the module and test they moved
/// from — one per line, so the list is long.
#[expect(
    clippy::too_many_lines,
    reason = "a flat list of one `case!` per native case"
)]
pub fn trials() -> Vec<Trial> {
    macro_rules! case {
        ($module:literal, $test:ident) => {
            Trial::test(concat!($module, "::", stringify!($test)), || {
                $test();
                Ok(())
            })
        };
    }
    crate::harness::trials(vec![
        case!(
            "appkit::colors",
            extended_linear_display_p3_preserves_space_and_hdr_channels
        ),
        case!(
            "appkit::host_view",
            a_child_invalidation_inside_layout_does_not_reenter_the_pass
        ),
        case!(
            "appkit::input_view",
            the_text_input_client_selectors_register_under_appkits_names
        ),
        case!(
            "appkit::input_view",
            a_fresh_input_view_reports_no_marked_text
        ),
        case!(
            "appkit::input_view",
            valid_attributes_for_marked_text_returns_attribute_names
        ),
        case!(
            "appkit::input_view",
            marked_text_composes_against_the_client_document
        ),
        case!(
            "appkit::input_view",
            insert_text_replaces_replacement_range_marked_range_or_selection
        ),
        case!(
            "appkit::input_view",
            do_command_by_selector_maps_to_client_editing_commands
        ),
        case!(
            "appkit::input_view",
            key_down_routes_through_text_input_context_only_while_editing
        ),
        case!(
            "appkit::input_view",
            attributed_substring_for_proposed_range_reads_and_clamps_document
        ),
        case!(
            "appkit::input_view",
            first_rect_and_character_index_convert_between_view_and_screen
        ),
        case!(
            "appkit::input_view",
            text_input_notifier_resets_and_invalidates_cleanly
        ),
        case!(
            "appkit::input_view",
            an_input_view_without_a_client_is_an_empty_document
        ),
        case!(
            "appkit::input_view",
            a_mouse_press_and_release_carry_the_platform_click_count
        ),
        case!(
            "appkit::input_view",
            a_mouse_event_and_exit_report_top_left_coordinates_in_the_flipped_view
        ),
        case!(
            "appkit::input_view",
            a_wheel_event_reports_its_gesture_and_momentum_phase
        ),
        case!(
            "appkit::input_view",
            the_paste_action_delivers_the_pasteboard_text_and_validates_against_it
        ),
        case!("appkit::input_view", command_v_is_a_paste_and_never_a_key),
        case!(
            "appkit::input_view",
            key_equivalent_handler_claims_shortcuts_and_avoids_duplicate_key_down
        ),
        case!(
            "appkit::input_view",
            flags_changed_emits_modifier_press_and_release_without_throwing
        ),
        case!(
            "appkit::input_view",
            reset_preserves_cg_event_text_insertion_before_and_after_marked_text
        ),
        case!(
            "appkit::input_view",
            stream_text_input_client_delivers_key_before_text_and_cjk_compositions
        ),
        case!(
            "appkit::metal_presenter",
            a_presenter_resumes_after_idle_and_rejects_stale_frames
        ),
        case!(
            "appkit::metal_presenter",
            a_presenter_on_a_screenless_window_delivers_nothing
        ),
        case!("appkit::label", a_factory_label_survives_debug_ivar_checks),
        case!(
            "appkit::label",
            a_label_draws_its_text_at_the_top_of_an_oversized_frame
        ),
        case!(
            "appkit::label",
            a_labels_hit_test_geometry_follows_its_layout
        ),
        case!(
            "appkit::visibility",
            a_windowed_view_is_presentable_until_clipped_or_hidden
        ),
        case!(
            "appkit::visibility",
            ancestor_emissions_reach_a_descendants_subscribed_wake
        ),
        case!(
            "appkit::window",
            a_window_starts_hidden_with_the_requested_style
        ),
        case!("appkit::window", closing_a_window_fires_on_close),
        case!(
            "appkit::window",
            the_wrapper_forwards_title_level_size_and_content
        ),
        case!(
            "capture",
            a_capture_preserves_containment_and_survives_release
        ),
        case!(
            "capture",
            a_detached_capture_renders_and_teardown_stays_clean
        ),
        case!("capture", a_hidden_capture_renders_without_revealing),
        case!(
            "capture",
            capture_window_draws_controls_with_active_key_appearance
        ),
        case!(
            "capture",
            capture_preserves_background_behind_prominent_glass_button
        ),
        case!(
            "capture",
            render_server_captures_glass_and_orientation_without_windows
        ),
        case!(
            "appkit::text_field",
            a_fields_edit_path_carries_selection_undo_and_change
        ),
        case!(
            "appkit::text_field",
            a_single_line_fields_replacement_keeps_its_line_invariant
        ),
        case!(
            "appkit::text_field",
            a_plain_field_drops_chrome_while_keeping_editing_and_focus
        ),
        case!(
            "appkit::text_field",
            the_edit_menu_handler_appends_to_the_field_editors_menu
        ),
        case!(
            "appkit::text_field",
            a_fields_history_observation_retires_when_editing_moves
        ),
        case!(
            "appkit::dynamic_range",
            reactive_parent_update_propagates_to_untagged_sublayers_and_preserves_nested_override
        ),
    ])
}

/// The extended linear Display-P3 constructor must land in that space —
/// not extended linear sRGB — and pass HDR channels straight through
/// instead of clamping or baking headroom away.
fn extended_linear_display_p3_preserves_space_and_hdr_channels() {
    use cocoa_ui::appkit::colors;
    use cocoa_ui::objc2_core_graphics::{
        CGColor, CGColorSpace, kCGColorSpaceExtendedLinearDisplayP3,
    };

    let color = colors::extended_linear_display_p3(1.5, 0.25, 0.5, 0.8);
    let cg = color.CGColor();
    let space = CGColor::color_space(Some(&cg)).expect("an RGB CGColor has a color space");
    let name = CGColorSpace::name(Some(&space)).expect("a named color space reports its name");
    // SAFETY: the static is a `CFString` constant exported by Core Graphics.
    let expected = unsafe { kCGColorSpaceExtendedLinearDisplayP3 }.to_string();
    assert_eq!(name.to_string(), expected);
    assert_eq!(CGColor::number_of_components(Some(&cg)), 4);
    // SAFETY: `components` is valid for `number_of_components` entries.
    let channels = unsafe { std::slice::from_raw_parts(CGColor::components(Some(&cg)), 4) };
    assert!((channels[0] - 1.5).abs() < f64::EPSILON);
    assert!((channels[3] - 0.8).abs() < f64::EPSILON);
}

/// Regression test for the layout-invalidation loop: a label whose width
/// changes inside the parent's layout pass invalidates upward; the old
/// ancestor walk re-entered `layout` synchronously and looped at 85% CPU.
/// The fixed path only marks ancestors dirty, so the handler's call count
/// stays bounded across a few passes.
fn a_child_invalidation_inside_layout_does_not_reenter_the_pass() {
    let mtm = marker();
    let host = HostView::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0));
    let label = Label::new(mtm);
    label.set_text("content");
    host.add_subview(&label);

    let calls = Rc::new(Cell::new(0));
    host.set_layout_handler({
        let calls = Rc::clone(&calls);
        move |view| {
            calls.set(calls.get() + 1);
            let remaining = view.bounds().size.width - label.intrinsicContentSize().width;
            if calls.get() == 1 && remaining > 40.0 {
                // Mutate a child mid-pass: the label's intrinsic size
                // invalidates upward. A synchronous ancestor walk would
                // recurse into this handler before it returns.
                label.setFrameSize(cocoa_ui::objc2_foundation::NSSize::new(
                    label.frame().size.width + 20.0,
                    label.frame().size.height,
                ));
            }
        }
    });

    host.set_needs_layout();
    host.layout_if_needed();
    // The second pass is itself the flush the mid-pass invalidation waits
    // on: `layoutSubtreeIfNeeded` is the platform's synchronous layout API —
    // no run-loop wait stands in for it.
    host.layout_if_needed();

    assert!(
        calls.get() <= 4,
        "layout re-entered {} times — invalidation must mark, not recurse",
        calls.get(),
    );
    assert!(calls.get() >= 1);
}

/// Regression test for the selector-override defect: `#[unsafe(method(..))]`
/// names compile regardless of spelling, and a method declared under a
/// `snake_case` name was never installed under the `AppKit` selector —
/// `NSTextInputContext::initWithClient:` then threw on the missing
/// `NSTextInputClient` methods. Assert the `ObjC` selectors `AppKit` calls
/// actually resolve on the class.
fn the_text_input_client_selectors_register_under_appkits_names() {
    let mtm = marker();
    // `new` itself performs `initWithClient:` — the call that threw when
    // the selectors were missing.
    let view = InputView::new(mtm);
    for selector in [
        sel!(insertText:replacementRange:),
        sel!(doCommandBySelector:),
        sel!(setMarkedText:selectedRange:replacementRange:),
        sel!(unmarkText),
        sel!(selectedRange),
        sel!(markedRange),
        sel!(hasMarkedText),
        sel!(attributedSubstringForProposedRange:actualRange:),
        sel!(validAttributesForMarkedText),
        sel!(firstRectForCharacterRange:actualRange:),
        sel!(characterIndexForPoint:),
        sel!(isFlipped),
        sel!(paste:),
        sel!(performKeyEquivalent:),
        sel!(validateMenuItem:),
        sel!(validateUserInterfaceItem:),
    ] {
        // SAFETY: `respondsToSelector:` is a plain `NSObject` query on the
        // live view.
        let responds: Bool = unsafe { msg_send![&*view, respondsToSelector: selector] };
        assert!(
            responds.as_bool(),
            "CocoaUiInputView must respond to {}",
            selector.name().to_string_lossy(),
        );
    }
}

/// `markedRange`/`selectedRange` answer UTF-16 `NSRange`s: an empty document
/// reports `NSNotFound`.
fn a_fresh_input_view_reports_no_marked_text() {
    let mtm = marker();
    let view = InputView::new(mtm);
    // SAFETY: `markedRange` is the view's own getter.
    let marked: NSRange = unsafe { msg_send![&*view, markedRange] };
    assert_eq!(marked.location, NSNotFound.cast_unsigned());
    assert_eq!(marked.length, 0);
    // SAFETY: `hasMarkedText` is the view's own getter.
    let has_marked: Bool = unsafe { msg_send![&*view, hasMarkedText] };
    assert!(!has_marked.as_bool());
}

/// `validAttributesForMarkedText` must answer an `NSArray` of attribute
/// names — `NSTextInputContext` reads it during composition setup.
fn valid_attributes_for_marked_text_returns_attribute_names() {
    let mtm = marker();
    let view = InputView::new(mtm);
    let attributes: Retained<NSArray<NSString>> =
        // SAFETY: `validAttributesForMarkedText` is the view's own getter.
        unsafe { msg_send![&*view, validAttributesForMarkedText] };
    assert!(attributes.count() >= 3);
}

/// A document in UTF-16 units, the model a [`TextInputClient`] edits.
#[derive(Debug)]
struct TestClient {
    text: RefCell<Vec<u16>>,
    selection: RefCell<Range<usize>>,
    marked: RefCell<Option<Range<usize>>>,
    editing: Cell<bool>,
    returns: Cell<u32>,
    last_closest_point: Cell<Option<kurbo::Point>>,
}

impl TestClient {
    fn new(text: &str) -> Rc<Self> {
        let text: Vec<u16> = text.encode_utf16().collect();
        let end = text.len();
        Rc::new(Self {
            text: RefCell::new(text),
            selection: RefCell::new(end..end),
            marked: RefCell::new(None),
            editing: Cell::new(true),
            returns: Cell::new(0),
            last_closest_point: Cell::new(None),
        })
    }

    fn document(&self) -> String {
        String::from_utf16(&self.text.borrow()).expect("the document is valid UTF-16")
    }

    fn select(&self, range: Range<usize>) {
        self.selection.replace(range);
    }
}

/// A count of UTF-16 units as the 10-point-wide cells [`TestClient`] lays its
/// geometry out in.
fn cells(units: usize) -> f64 {
    f64::from(u32::try_from(units).expect("test documents are small")) * 10.0
}

impl TextInputClient for TestClient {
    fn is_editing(&self) -> bool {
        self.editing.get()
    }

    fn traits(&self) -> TextInputTraits {
        TextInputTraits::default()
    }

    fn len(&self) -> usize {
        self.text.borrow().len()
    }

    fn text(&self, range: Range<usize>) -> String {
        String::from_utf16_lossy(&self.text.borrow()[range])
    }

    fn selection(&self) -> Range<usize> {
        self.selection.borrow().clone()
    }

    fn set_selection(&self, range: Range<usize>) {
        self.selection.replace(range);
    }

    fn marked_range(&self) -> Option<Range<usize>> {
        self.marked.borrow().clone()
    }

    fn set_marked_text(&self, text: &str, selected: Range<usize>) {
        let range = self.marked_range().unwrap_or_else(|| self.selection());
        let units: Vec<u16> = text.encode_utf16().collect();
        let start = range.start;
        let end = start + units.len();
        self.text.borrow_mut().splice(range, units);
        self.marked.replace(Some(start..end));
        self.selection
            .replace(start + selected.start..start + selected.end);
    }

    fn unmark_text(&self) {
        self.marked.replace(None);
    }

    fn replace(&self, range: Range<usize>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let end = range.start + units.len();
        self.text.borrow_mut().splice(range, units);
        self.marked.replace(None);
        self.selection.replace(end..end);
    }

    fn first_rect(&self, range: Range<usize>) -> Rect {
        Rect::new(cells(range.start), 10.0, 10.0, 20.0)
    }

    fn caret_rect(&self, offset: usize) -> Rect {
        Rect::new(cells(offset), 10.0, 1.0, 20.0)
    }

    fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        vec![Rect::new(
            cells(range.start),
            10.0,
            cells(range.end - range.start),
            20.0,
        )]
    }

    fn closest_offset(&self, point: kurbo::Point) -> usize {
        self.last_closest_point.set(Some(point));
        (0..=self.len())
            .min_by(|a, b| {
                (cells(*a) - point.x)
                    .abs()
                    .total_cmp(&(cells(*b) - point.x).abs())
            })
            .expect("the range is never empty")
    }

    fn perform_return(&self) {
        self.returns.set(self.returns.get() + 1);
    }
}

/// An `InputView` over a [`TestClient`] holding `text`, caret at the end.
fn view_over(text: &str) -> (Retained<InputView>, Rc<TestClient>) {
    let view = InputView::new(marker());
    let client = TestClient::new(text);
    view.set_text_input_client(client.clone());
    (view, client)
}

/// `NSNotFound` in `NSRange`'s indexing domain.
const NOT_FOUND: usize = NSNotFound.cast_unsigned();

/// An input method composes in place: `setMarkedText:selectedRange:replacementRange:`
/// marks and selects inside the client's document, `markedRange` and `selectedRange`
/// report UTF-16 offsets (a surrogate pair counts two), an empty mark abandons the
/// composition, `unmarkText` commits it, and an explicit replacement range replaces
/// that span.
fn marked_text_composes_against_the_client_document() {
    let (view, client) = view_over("ab");
    let no_replace = NSRange::new(NOT_FOUND, 0);

    let mark = NSString::from_str("ni\u{1F600}");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(&mark, NSRange::new(2, 0), no_replace);
    }
    assert_eq!(client.document(), "abni\u{1F600}");
    assert!(view.hasMarkedText());
    assert_eq!(view.markedRange(), NSRange::new(2, 4));
    assert_eq!(view.selectedRange(), NSRange::new(4, 0));

    // A second update replaces the mark, not the document before it, with CJK text.
    let cjk = NSString::from_str("中日本한");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(&cjk, NSRange::new(2, 1), no_replace);
    }
    assert_eq!(client.document(), "ab中日本한");
    assert_eq!(view.markedRange(), NSRange::new(2, 4));
    assert_eq!(view.selectedRange(), NSRange::new(4, 1));

    view.unmarkText();
    assert_eq!(
        client.document(),
        "ab中日本한",
        "unmarking commits the text"
    );
    assert!(!view.hasMarkedText());
    assert_eq!(view.markedRange(), NSRange::new(NOT_FOUND, 0));
    assert_eq!(view.selectedRange(), NSRange::new(4, 1));

    // An empty mark abandons a composition.
    client.select(6..6);
    let temp = NSString::from_str("x");
    let empty = NSString::from_str("");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(&temp, NSRange::new(1, 0), no_replace);
        assert_eq!(client.document(), "ab中日本한x");
        view.setMarkedText_selectedRange_replacementRange(&empty, NSRange::new(0, 0), no_replace);
    }
    assert_eq!(client.document(), "ab中日本한");
    assert!(!view.hasMarkedText());

    // An explicit replacement range targets that span (e.g. accent picker).
    let accent = NSString::from_str("é");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(
            &accent,
            NSRange::new(1, 0),
            NSRange::new(1, 1),
        );
    }
    assert_eq!(client.document(), "aé中日本한");
    assert_eq!(view.markedRange(), NSRange::new(1, 1));
    assert_eq!(view.selectedRange(), NSRange::new(2, 0));
}

/// `insertText:replacementRange:` replaces an explicit replacement range when
/// valid, else the marked range, else the selection, and accepts both
/// `NSString` and `NSAttributedString`.
fn insert_text_replaces_replacement_range_marked_range_or_selection() {
    let (view, client) = view_over("hello world");
    let no_replace = NSRange::new(NOT_FOUND, 0);

    client.select(0..5);
    let bye = NSString::from_str("bye");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe { view.insertText_replacementRange(&bye, no_replace) };
    assert_eq!(client.document(), "bye world");
    assert_eq!(view.selectedRange(), NSRange::new(3, 0));

    let mark = NSString::from_str("wo");
    let attributed =
        NSAttributedString::initWithString(NSAttributedString::alloc(), &NSString::from_str("W"));
    // SAFETY: `NSString` and `NSAttributedString` are valid text arguments.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(&mark, NSRange::new(2, 0), no_replace);
        assert_eq!(client.document(), "byewo world");
        view.insertText_replacementRange(&attributed, no_replace);
    }
    assert_eq!(
        client.document(),
        "byeW world",
        "the committed text replaced the mark, not the selection"
    );
    assert!(!view.hasMarkedText());

    // Explicit replacement range replaces the specified slice directly.
    let accent = NSString::from_str("é");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe { view.insertText_replacementRange(&accent, NSRange::new(2, 1)) };
    assert_eq!(client.document(), "byéW world");
    assert_eq!(view.selectedRange(), NSRange::new(3, 0));
}

/// `doCommandBySelector:` maps `AppKit`'s editing selectors onto the client's
/// commands: backward/forward grapheme deletion, return, and cancelling an
/// active composition, while unhandled commands do not mutate the document.
fn do_command_by_selector_maps_to_client_editing_commands() {
    let (view, client) = view_over("a\u{1F600}");
    let no_replace = NSRange::new(NOT_FOUND, 0);

    // SAFETY: standard `NSStandardKeyBindingResponding` selectors.
    unsafe {
        view.doCommandBySelector(sel!(deleteBackward:));
        assert_eq!(client.document(), "a", "a surrogate pair deletes whole");
        assert_eq!(view.selectedRange(), NSRange::new(1, 0));

        client.replace(1..1, "e\u{301}");
        view.doCommandBySelector(sel!(deleteBackward:));
        assert_eq!(client.document(), "a", "a combining sequence deletes whole");

        client.replace(1..1, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
        view.doCommandBySelector(sel!(deleteBackward:));
        assert_eq!(client.document(), "a", "a ZWJ sequence deletes whole");

        client.replace(1..1, "b\u{1F600}c");
        client.select(1..1);
        view.doCommandBySelector(sel!(deleteForward:));
        assert_eq!(client.document(), "a\u{1F600}c");
        view.doCommandBySelector(sel!(deleteForward:));
        assert_eq!(
            client.document(),
            "ac",
            "forward delete removes surrogate pair whole"
        );

        client.select(0..2);
        view.doCommandBySelector(sel!(deleteForward:));
        assert_eq!(client.document(), "", "forward delete removes selection");

        // Deleting at boundaries is a no-op.
        view.doCommandBySelector(sel!(deleteBackward:));
        view.doCommandBySelector(sel!(deleteForward:));
        assert_eq!(client.document(), "");

        // Return selectors invoke `perform_return`.
        view.doCommandBySelector(sel!(insertNewline:));
        view.doCommandBySelector(sel!(insertLineBreak:));
        view.doCommandBySelector(sel!(insertNewlineIgnoringFieldEditor:));
        assert_eq!(client.returns.get(), 3);

        // `cancelOperation:` cancels marked text when composing and leaves an
        // unmarked document untouched.
        client.replace(0..0, "hi");
        let mark = NSString::from_str("中日本한");
        view.setMarkedText_selectedRange_replacementRange(&mark, NSRange::new(4, 0), no_replace);
        assert_eq!(client.document(), "hi中日本한");
        view.doCommandBySelector(sel!(cancelOperation:));
        assert_eq!(client.document(), "hi");
        assert!(!view.hasMarkedText());
        view.doCommandBySelector(sel!(cancelOperation:));
        assert_eq!(client.document(), "hi");
    }
}

/// `keyDown:` sends events through `NSTextInputContext` only while the client
/// is editing; outside editing every key reaches the event handler directly,
/// and while editing only commands not handled by the client fall through.
fn key_down_routes_through_text_input_context_only_while_editing() {
    let (view, client) = view_over("hi");
    let events = recording(&view);
    let key = |characters: &str, code: u16| {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            NSEventType::KeyDown,
            NSPoint::ZERO,
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            &NSString::from_str(characters),
            &NSString::from_str(characters),
            false,
            code,
        )
        .expect("a key event constructs")
    };
    let key_count = || {
        take(&events, |event| match event {
            SurfaceEvent::Key { pressed: true, .. } => Some(()),
            _ => None,
        })
        .len()
    };

    // Not editing: typing 'a' (keyCode 0) goes straight to the event handler.
    client.editing.set(false);
    view.keyDown(&key("a", 0));
    assert_eq!(client.document(), "hi");
    assert_eq!(key_count(), 1);

    // Editing: typing 'a' goes through `NSTextInputContext` -> `insertText:`.
    client.editing.set(true);
    view.keyDown(&key("a", 0));
    assert_eq!(client.document(), "hia");
    assert_eq!(key_count(), 0);

    // Editing: Backspace (DEL, keyCode 51) -> `deleteBackward:` -> consumed.
    view.keyDown(&key("\u{7F}", 51));
    assert_eq!(client.document(), "hi");
    assert_eq!(key_count(), 0);

    // Editing without mark: Escape (keyCode 53) falls through as a `Key` event.
    view.keyDown(&key("\u{1B}", 53));
    assert_eq!(client.document(), "hi");
    assert_eq!(key_count(), 1);

    // Editing with mark: Escape cancels the composition and is consumed.
    let mark = NSString::from_str("中日本한");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(
            &mark,
            NSRange::new(4, 0),
            NSRange::new(NOT_FOUND, 0),
        );
    }
    view.keyDown(&key("\u{1B}", 53));
    assert_eq!(client.document(), "hi");
    assert!(!view.hasMarkedText());
    assert_eq!(key_count(), 0);
}

/// `attributedSubstringForProposedRange:actualRange:` reads UTF-16 substrings
/// from the client, clamps to document bounds, writes `actualRange`, and
/// answers `None` for empty, out-of-bounds or non-editing queries.
fn attributed_substring_for_proposed_range_reads_and_clamps_document() {
    let (view, client) = view_over("a\u{1F600}中日本한");
    // UTF-16 units: 'a'(1) + '😀'(2) + '中'(1) + '日'(1) + '本'(1) + '한'(1) = 7.
    assert_eq!(client.len(), 7);

    let mut actual = NSRange::new(0, 0);
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let sub = unsafe {
        view.attributedSubstringForProposedRange_actualRange(NSRange::new(1, 3), &raw mut actual)
    }
    .expect("in-bounds range returns substring");
    assert_eq!(sub.string().to_string(), "\u{1F600}中");
    assert_eq!(actual, NSRange::new(1, 3));

    // Extending past the end clamps to the document end.
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let clamped = unsafe {
        view.attributedSubstringForProposedRange_actualRange(NSRange::new(4, 50), &raw mut actual)
    }
    .expect("partially in-bounds range clamps");
    assert_eq!(clamped.string().to_string(), "日本한");
    assert_eq!(actual, NSRange::new(4, 3));

    // Null `actualRange` pointer is permitted.
    // SAFETY: null `actualRange` is explicitly allowed by `NSTextInputClient`.
    let with_null = unsafe {
        view.attributedSubstringForProposedRange_actualRange(
            NSRange::new(0, 1),
            std::ptr::null_mut(),
        )
    }
    .expect("null actualRange still returns substring");
    assert_eq!(with_null.string().to_string(), "a");

    // Empty, out-of-bounds, and `NSNotFound` ranges return `None`.
    for invalid in [
        NSRange::new(2, 0),
        NSRange::new(7, 2),
        NSRange::new(99, 1),
        NSRange::new(NOT_FOUND, 0),
    ] {
        // SAFETY: `actual` is a valid stack `NSRange` pointer.
        let none = unsafe {
            view.attributedSubstringForProposedRange_actualRange(invalid, &raw mut actual)
        };
        assert!(none.is_none(), "range {invalid:?} must return None");
        assert_eq!(actual, NSRange::new(NOT_FOUND, 0));
    }

    // While not editing, no text is reported.
    client.editing.set(false);
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let hidden = unsafe {
        view.attributedSubstringForProposedRange_actualRange(NSRange::new(0, 3), &raw mut actual)
    };
    assert!(hidden.is_none());
}

/// `firstRectForCharacterRange:actualRange:` converts the client's top-left
/// logical rect into screen coordinates without double-flipping, and
/// `characterIndexForPoint:` performs the exact inverse screen -> view lookup.
fn first_rect_and_character_index_convert_between_view_and_screen() {
    let mtm = marker();
    let (view, client) = view_over("hello");
    let window = Window::new(
        mtm,
        Rect::new(100.0, 200.0, 400.0, 300.0),
        WindowStyle::empty(),
    );
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    view.setFrame(NSRect::new(
        NSPoint::ZERO,
        cocoa_ui::objc2_foundation::NSSize::new(400.0, 300.0),
    ));

    // A non-empty range at UTF-16 offset 3: client reports logical
    // `(x=30, y=10, w=10, h=20)` in the flipped 400x300 view.
    let mut actual = NSRange::new(0, 0);
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let screen_rect = unsafe {
        view.firstRectForCharacterRange_actualRange(NSRange::new(3, 10), &raw mut actual)
    };
    assert_eq!(actual, NSRange::new(3, 2), "range clamps to document end");
    let content_screen = window
        .native()
        .contentRectForFrameRect(window.native().frame());
    let expected_x = content_screen.origin.x + 30.0;
    let expected_y = content_screen.origin.y + (300.0 - 10.0 - 20.0);
    assert!(
        (screen_rect.origin.x - expected_x).abs() < 0.5
            && (screen_rect.origin.y - expected_y).abs() < 0.5
            && (screen_rect.size.width - 10.0).abs() < 0.5
            && (screen_rect.size.height - 20.0).abs() < 0.5,
        "expected screen rect ({expected_x}, {expected_y}, 10, 20), got {screen_rect:?}"
    );

    // An empty range queries `caret_rect` (width 1.0 instead of 10.0).
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let caret_screen =
        unsafe { view.firstRectForCharacterRange_actualRange(NSRange::new(2, 0), &raw mut actual) };
    assert_eq!(actual, NSRange::new(2, 0));
    assert!((caret_screen.size.width - 1.0).abs() < 0.5);
    assert!((caret_screen.origin.x - (content_screen.origin.x + 20.0)).abs() < 0.5);

    // Round-trip: passing the center of `screen_rect` back into
    // `characterIndexForPoint:` recovers logical `(x≈35, y≈20)` and offset 3.
    let probe = NSPoint::new(
        screen_rect.origin.x + 1.0,
        f64::mul_add(screen_rect.size.height, 0.5, screen_rect.origin.y),
    );
    let index = view.characterIndexForPoint(probe);
    assert_eq!(index, 3);
    let local = client
        .last_closest_point
        .get()
        .expect("characterIndexForPoint queried closest_offset");
    assert!(
        (local.x - 31.0).abs() < 0.5 && (local.y - 20.0).abs() < 0.5,
        "expected view-local (31, 20), got {local:?}"
    );

    // While not editing, geometry queries return zero / `NSNotFound`.
    client.editing.set(false);
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let empty_rect =
        unsafe { view.firstRectForCharacterRange_actualRange(NSRange::new(0, 1), &raw mut actual) };
    assert_eq!(empty_rect, NSRect::ZERO);
    assert_eq!(actual, NSRange::new(NOT_FOUND, 0));
    assert_eq!(view.characterIndexForPoint(probe), NOT_FOUND);

    window.close();
}

/// `TextInputNotifier` drives `NSTextInputContext`'s coordinate invalidation
/// and marked-text discard, unmarking any live composition on `reset()`, and
/// turns into a no-op once the view is dropped.
fn text_input_notifier_resets_and_invalidates_cleanly() {
    let (view, client) = view_over("ab");
    let notifier = view.text_input_notifier();
    let mark = NSString::from_str("中日本한");
    // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
    unsafe {
        view.setMarkedText_selectedRange_replacementRange(
            &mark,
            NSRange::new(4, 0),
            NSRange::new(NOT_FOUND, 0),
        );
    }
    assert!(view.hasMarkedText());

    notifier.will_change_text();
    notifier.did_change_text();
    notifier.will_change_selection();
    notifier.did_change_selection();
    assert!(
        view.hasMarkedText(),
        "coordinate invalidation preserves an active mark"
    );

    notifier.reset();
    assert!(
        !view.hasMarkedText(),
        "reset discards the context's mark and unmarks the document"
    );
    assert_eq!(client.marked_range(), None);
    assert_eq!(client.document(), "ab中日本한");

    // Once the view is released every notifier call is a no-op.
    drop(view);
    notifier.will_change_text();
    notifier.did_change_text();
    notifier.will_change_selection();
    notifier.did_change_selection();
    notifier.reset();
}

/// Without a client the view is an empty, non-editing document that ignores
/// text edits and reports `NSNotFound` for ranges and hit-testing.
fn an_input_view_without_a_client_is_an_empty_document() {
    let view = InputView::new(marker());
    let no_replace = NSRange::new(NOT_FOUND, 0);
    let text = NSString::from_str("ignored");

    // SAFETY: `NSString` and standard selectors are valid protocol arguments.
    unsafe {
        view.insertText_replacementRange(&text, no_replace);
        view.setMarkedText_selectedRange_replacementRange(&text, NSRange::new(0, 0), no_replace);
        view.doCommandBySelector(sel!(deleteBackward:));
        view.doCommandBySelector(sel!(insertNewline:));
    }
    view.unmarkText();

    assert!(!view.hasMarkedText());
    assert_eq!(view.markedRange(), NSRange::new(NOT_FOUND, 0));
    assert_eq!(view.selectedRange(), NSRange::new(NOT_FOUND, 0));
    let mut actual = NSRange::new(0, 0);
    // SAFETY: `actual` is a valid stack `NSRange` pointer.
    let sub = unsafe {
        view.attributedSubstringForProposedRange_actualRange(NSRange::new(0, 1), &raw mut actual)
    };
    assert!(sub.is_none());
    assert_eq!(actual, NSRange::new(NOT_FOUND, 0));
    assert_eq!(view.characterIndexForPoint(NSPoint::ZERO), NOT_FOUND);
}

/// Records every event an input view hands its handler.
fn recording(view: &InputView) -> Rc<RefCell<Vec<SurfaceEvent>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    view.set_event_handler({
        let events = Rc::clone(&events);
        move |event| events.borrow_mut().push(event)
    });
    events
}

/// The events of `events` that satisfy `pick`, drained.
fn take<T>(
    events: &RefCell<Vec<SurfaceEvent>>,
    pick: impl Fn(SurfaceEvent) -> Option<T>,
) -> Vec<T> {
    events.take().into_iter().filter_map(pick).collect()
}

/// A mouse press or release is a pointer button with the click count
/// `NSEvent.clickCount` reports — on the release, the count of the press
/// it ends — for the primary and the secondary button alike.
fn a_mouse_press_and_release_carry_the_platform_click_count() {
    let mtm = marker();
    let view = InputView::new(mtm);
    let events = recording(&view);
    let mouse = |kind, count| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            NSPoint::new(5.0, 5.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            1,
            count,
            1.0,
        )
        .expect("a mouse event constructs")
    };
    let buttons = || {
        take(&events, |event| match event {
            SurfaceEvent::PointerButton {
                pressed,
                button,
                click_count,
                ..
            } => Some((pressed, button, click_count.get())),
            _ => None,
        })
    };
    for count in [1, 2, 3, 7] {
        view.mouseDown(&mouse(NSEventType::LeftMouseDown, count));
        view.mouseUp(&mouse(NSEventType::LeftMouseUp, count));
        let count = u32::try_from(count).expect("a small count");
        assert_eq!(
            buttons(),
            [
                (true, PointerButton::Primary, count),
                (false, PointerButton::Primary, count)
            ]
        );
    }
    view.rightMouseDown(&mouse(NSEventType::RightMouseDown, 2));
    view.rightMouseUp(&mouse(NSEventType::RightMouseUp, 2));
    assert_eq!(
        buttons(),
        [
            (true, PointerButton::Secondary, 2),
            (false, PointerButton::Secondary, 2)
        ]
    );
}

/// `InputView` overrides `isFlipped` to `true`, so `convertPoint:fromView:`
/// already yields top-left-origin view coordinates; a mouse press near the
/// bottom of a 200x100 window (`AppKit` `y = 20`) must land at `y = 80`, and
/// `mouseExited:` clears hover with `position: None`.
fn a_mouse_event_and_exit_report_top_left_coordinates_in_the_flipped_view() {
    use cocoa_ui::input::TouchKind;

    let mtm = marker();
    let view = InputView::new(mtm);
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 200.0, 100.0), WindowStyle::empty());
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    let events = recording(&view);
    let press = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDown,
        NSPoint::new(30.0, 20.0),
        NSEventModifierFlags::empty(),
        0.0,
        window.native().windowNumber(),
        None,
        1,
        1,
        1.0,
    )
    .expect("a mouse event constructs");
    view.mouseDown(&press);
    let positions = take(&events, |event| match event {
        SurfaceEvent::PointerButton { position, .. } => Some((position.x, position.y)),
        _ => None,
    });
    assert_eq!(positions, [(30.0, 80.0)]);

    // SAFETY: `userData` is null and never dereferenced by `mouseExited:`.
    let exit = unsafe {
        NSEvent::enterExitEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_trackingNumber_userData(
            NSEventType::MouseExited,
            NSPoint::new(30.0, 20.0),
            NSEventModifierFlags::empty(),
            0.0,
            window.native().windowNumber(),
            None,
            1,
            0,
            std::ptr::null_mut(),
        )
    }
    .expect("an exit event constructs");
    view.mouseExited(&exit);
    let exits = take(&events, |event| match event {
        SurfaceEvent::Hover { position, kind } => Some((position, kind)),
        _ => None,
    });
    assert_eq!(exits, [(None, TouchKind::IndirectPointer)]);
    window.close();
}

/// A wheel event's scroll phase follows `AppKit`'s gesture and momentum
/// phases: fingers on the trackpad are `Contact`, the inertia after lift-off
/// is `Momentum`, a wheel notch or a precise device with no gesture is
/// `Discrete`, and fingers resting before any scroll (`MayBegin`) deliver
/// nothing.
fn a_wheel_event_reports_its_gesture_and_momentum_phase() {
    use cocoa_ui::input::{GesturePhase, ScrollPhase, ScrollUnit};
    use objc2_core_graphics::{CGEvent, CGEventField, CGScrollEventUnit};

    let mtm = marker();
    let view = InputView::new(mtm);
    let events = recording(&view);
    let wheel = |unit, continuous: bool, phase: i64, momentum: i64| {
        let cg = CGEvent::new_scroll_wheel_event2(None, unit, 1, 10, 0, 0)
            .expect("CoreGraphics builds a scroll-wheel event");
        CGEvent::set_integer_value_field(
            Some(&cg),
            CGEventField::ScrollWheelEventIsContinuous,
            i64::from(continuous),
        );
        CGEvent::set_integer_value_field(
            Some(&cg),
            CGEventField::ScrollWheelEventScrollPhase,
            phase,
        );
        CGEvent::set_integer_value_field(
            Some(&cg),
            CGEventField::ScrollWheelEventMomentumPhase,
            momentum,
        );
        NSEvent::eventWithCGEvent(&cg).expect("AppKit wraps the wheel event")
    };
    let scrolls = || {
        take(&events, |event| match event {
            SurfaceEvent::Scroll { unit, phase, .. } => Some((unit, phase)),
            _ => None,
        })
    };

    for (phase, momentum, expected) in [
        (BEGAN, 0, ScrollPhase::Contact(GesturePhase::Began)),
        (CHANGED, 0, ScrollPhase::Contact(GesturePhase::Changed)),
        (ENDED, 0, ScrollPhase::Contact(GesturePhase::Ended)),
        (CANCELLED, 0, ScrollPhase::Contact(GesturePhase::Cancelled)),
        (
            0,
            MOMENTUM_BEGIN,
            ScrollPhase::Momentum(GesturePhase::Began),
        ),
        (
            0,
            MOMENTUM_CONTINUE,
            ScrollPhase::Momentum(GesturePhase::Changed),
        ),
        (0, MOMENTUM_END, ScrollPhase::Momentum(GesturePhase::Ended)),
        // A precise device that reports no gesture is complete per event.
        (0, 0, ScrollPhase::Discrete),
    ] {
        view.scrollWheel(&wheel(CGScrollEventUnit::Pixel, true, phase, momentum));
        assert_eq!(scrolls(), [(ScrollUnit::Pixel, expected)]);
    }

    // A wheel notch counts lines and is complete on its own.
    view.scrollWheel(&wheel(CGScrollEventUnit::Line, false, 0, 0));
    assert_eq!(scrolls(), [(ScrollUnit::Line, ScrollPhase::Discrete)]);

    // Resting fingers have scrolled nothing yet.
    view.scrollWheel(&wheel(CGScrollEventUnit::Pixel, true, MAY_BEGIN, 0));
    assert_eq!(scrolls(), []);
}

/// Runs `body` with the general pasteboard holding `text` (or nothing),
/// putting the user's text back afterwards.
fn with_pasteboard(text: Option<&str>, body: impl FnOnce()) {
    use cocoa_ui::objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};

    let pasteboard = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardTypeString` is a system constant.
    let kind = unsafe { NSPasteboardTypeString };
    let before = pasteboard.stringForType(kind);
    pasteboard.clearContents();
    if let Some(text) = text {
        pasteboard.setString_forType(&NSString::from_str(text), kind);
    }
    body();
    pasteboard.clearContents();
    if let Some(before) = before {
        pasteboard.setString_forType(&before, kind);
    }
}

/// The Edit menu's Paste sends `paste:` down the responder chain: the view
/// delivers the pasteboard's text as a paste, and validates the menu item
/// enabled only while the pasteboard has text.
fn the_paste_action_delivers_the_pasteboard_text_and_validates_against_it() {
    let mtm = marker();
    let view = InputView::new(mtm);
    let events = recording(&view);
    let item = NSMenuItem::new(mtm);
    // SAFETY: `paste:` is a valid action selector; the item has no target.
    unsafe { item.setAction(Some(sel!(paste:))) };
    let pastes = || {
        take(&events, |event| match event {
            SurfaceEvent::Paste(text) => Some(text),
            _ => None,
        })
    };
    let validates = |item: &NSMenuItem| {
        // SAFETY: `validateMenuItem:` takes the menu item and answers a BOOL.
        let enabled: Bool = unsafe { msg_send![&*view, validateMenuItem: item] };
        enabled.as_bool()
    };
    let paste = || {
        // SAFETY: `paste:` takes the sender, which the view ignores.
        let _: () = unsafe { msg_send![&*view, paste: None::<&NSView>] };
    };

    with_pasteboard(Some("line one\nline two — 日本語 한국어"), || {
        assert!(
            validates(&item),
            "Paste is disabled with text on the pasteboard"
        );
        paste();
        assert_eq!(pastes(), ["line one\nline two — 日本語 한국어"]);
    });
    with_pasteboard(None, || {
        assert!(
            !validates(&item),
            "Paste is enabled with an empty pasteboard"
        );
        paste();
        assert_eq!(pastes(), Vec::<String>::new());
    });
    // Any other action the view implements stays enabled.
    let flipped = NSMenuItem::new(mtm);
    // SAFETY: `isFlipped` is a valid action selector; the item has no target.
    unsafe { flipped.setAction(Some(sel!(isFlipped))) };
    assert!(validates(&flipped));
}

/// Command-V on the focused surface is the paste command and nothing else:
/// one paste, and neither its press nor its release is also a key event —
/// whether or not the application has a Paste menu item.
fn command_v_is_a_paste_and_never_a_key() {
    use cocoa_ui::objc2_app_kit::NSResponder;

    let mtm = marker();
    let view = InputView::new(mtm);
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 200.0, 200.0), WindowStyle::empty());
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    let responder: &NSResponder = &view;
    assert!(window.native().makeFirstResponder(Some(responder)));
    let events = recording(&view);
    let key = |kind, flags, characters: &str, code| {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::ZERO,
            flags,
            0.0,
            window.native().windowNumber(),
            None,
            &NSString::from_str(characters),
            &NSString::from_str(characters),
            false,
            code,
        )
        .expect("a key event constructs")
    };
    let summary = || {
        take(&events, |event| match event {
            SurfaceEvent::Paste(text) => Some(format!("paste {text}")),
            SurfaceEvent::Key { pressed, .. } => Some(format!("key {pressed}")),
            _ => None,
        })
    };

    with_pasteboard(Some("pasted"), || {
        assert!(view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            "v",
            V
        )));
        view.keyUp(&key(
            NSEventType::KeyUp,
            NSEventModifierFlags::Command,
            "v",
            V,
        ));
        assert_eq!(summary(), ["paste pasted"]);

        // Lock state does not change the chord; any other modifier does.
        assert!(view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command | NSEventModifierFlags::CapsLock,
            "v",
            V
        )));
        view.keyUp(&key(
            NSEventType::KeyUp,
            NSEventModifierFlags::Command,
            "v",
            V,
        ));
        assert_eq!(summary(), ["paste pasted"]);
        assert!(!view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            "v",
            V
        )));
        assert!(!view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::empty(),
            "v",
            V
        )));
        assert_eq!(summary(), Vec::<String>::new());

        // A release that is not the shortcut's is still a key.
        view.keyUp(&key(
            NSEventType::KeyUp,
            NSEventModifierFlags::Command,
            "c",
            C,
        ));
        assert_eq!(summary(), ["key false"]);
    });

    // With nothing to paste the shortcut is still the command: no key.
    with_pasteboard(None, || {
        assert!(view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            "v",
            V
        )));
        view.keyUp(&key(
            NSEventType::KeyUp,
            NSEventModifierFlags::Command,
            "v",
            V,
        ));
        assert_eq!(summary(), Vec::<String>::new());
    });
    window.close();
}

/// A focused `InputView` queries its key-equivalent handler before `AppKit`'s
/// paste fallback and main menu: returning `true` consumes `Cmd+W` and `Cmd+V`
/// as `SurfaceEvent::Key` events, while returning `false` lets `performKeyEquivalent:`
/// fall through without emitting a duplicate `Key` event on a following `keyDown:`.
fn key_equivalent_handler_claims_shortcuts_and_avoids_duplicate_key_down() {
    use cocoa_ui::input::{Code, Modifiers};

    const W: u16 = 0x0D;
    const K: u16 = 0x28;
    const V: u16 = 0x09;

    let mtm = marker();
    let view = InputView::new(mtm);
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 200.0, 200.0), WindowStyle::empty());
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    assert!(window.native().makeFirstResponder(Some(&view)));

    let recorded = Rc::new(RefCell::new(Vec::<SurfaceEvent>::new()));
    let record_event = Rc::clone(&recorded);
    view.set_event_handler(move |event| record_event.borrow_mut().push(event));
    let record_equiv = Rc::clone(&recorded);
    view.set_key_equivalent_handler(move |event| {
        let claim = matches!(
            &event,
            SurfaceEvent::Key {
                code: Code::KeyW | Code::KeyV,
                modifiers,
                ..
            } if modifiers.contains(Modifiers::META)
        );
        record_equiv.borrow_mut().push(event);
        claim
    });
    recorded.borrow_mut().clear();

    let key = |kind, flags, characters: &str, code, timestamp| {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::ZERO,
            flags,
            timestamp,
            window.native().windowNumber(),
            None,
            &NSString::from_str(characters),
            &NSString::from_str(characters),
            false,
            code,
        )
        .expect("a key event constructs")
    };

    // Claimed Cmd+W returns true from performKeyEquivalent: and delivers KeyW.
    assert!(view.performKeyEquivalent(&key(
        NSEventType::KeyDown,
        NSEventModifierFlags::Command,
        "w",
        W,
        1.0,
    )));
    assert!(matches!(
        recorded.borrow().as_slice(),
        [SurfaceEvent::Key {
            pressed: true,
            code: Code::KeyW,
            modifiers,
            ..
        }] if modifiers.contains(Modifiers::META)
    ));
    recorded.borrow_mut().clear();

    // Claimed Cmd+V is delivered as KeyV rather than converted to local Paste.
    with_pasteboard(Some("local"), || {
        assert!(view.performKeyEquivalent(&key(
            NSEventType::KeyDown,
            NSEventModifierFlags::Command,
            "v",
            V,
            2.0,
        )));
    });
    assert!(matches!(
        recorded.borrow().as_slice(),
        [SurfaceEvent::Key {
            pressed: true,
            code: Code::KeyV,
            modifiers,
            ..
        }] if modifiers.contains(Modifiers::META)
    ));
    recorded.borrow_mut().clear();

    // Ignored Cmd+K returns false and suppresses a duplicate KeyK if keyDown: follows.
    let cmd_k = key(
        NSEventType::KeyDown,
        NSEventModifierFlags::Command,
        "k",
        K,
        3.0,
    );
    assert!(!view.performKeyEquivalent(&cmd_k));
    view.keyDown(&cmd_k);
    assert_eq!(
        recorded.borrow().len(),
        1,
        "ignored key equivalent must not deliver a duplicate keyDown event"
    );

    window.close();
}

/// Pressing and releasing modifier keys delivers `NSEventType::FlagsChanged`
/// to `InputView::flagsChanged:`. `FlagsChanged` does not implement
/// `isARepeat` or `charactersIgnoringModifiers`, so `InputView` must resolve
/// the modifier key from its keycode and emit `repeat: false` without
/// throwing an `NSInternalInconsistencyException` (#5663).
fn flags_changed_emits_modifier_press_and_release_without_throwing() {
    use cocoa_ui::input::{Code, Key, Modifiers, NamedKey};

    let mtm = marker();
    let view = InputView::new(mtm);
    let events = recording(&view);
    let flags_event = |flags, key_code: u16| {
        let empty = NSString::new();
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            NSEventType::FlagsChanged,
            NSPoint::ZERO,
            flags,
            0.0,
            0,
            None,
            &empty,
            &empty,
            false,
            key_code,
        )
        .expect("a FlagsChanged event constructs")
    };

    for (flags, key_code, expected_key, expected_code, expected_mod) in [
        (
            NSEventModifierFlags::Command,
            0x37,
            Key::Named(NamedKey::Meta),
            Code::MetaLeft,
            Modifiers::META,
        ),
        (
            NSEventModifierFlags::Shift,
            0x38,
            Key::Named(NamedKey::Shift),
            Code::ShiftLeft,
            Modifiers::SHIFT,
        ),
        (
            NSEventModifierFlags::Control,
            0x3B,
            Key::Named(NamedKey::Control),
            Code::ControlLeft,
            Modifiers::CONTROL,
        ),
        (
            NSEventModifierFlags::Option,
            0x3A,
            Key::Named(NamedKey::Alt),
            Code::AltLeft,
            Modifiers::ALT,
        ),
        (
            NSEventModifierFlags::CapsLock,
            0x39,
            Key::Named(NamedKey::CapsLock),
            Code::CapsLock,
            Modifiers::CAPS_LOCK,
        ),
    ] {
        view.flagsChanged(&flags_event(flags, key_code));
        view.flagsChanged(&flags_event(NSEventModifierFlags::empty(), key_code));
        let keys = take(&events, |event| match event {
            SurfaceEvent::Key {
                pressed,
                key,
                code,
                modifiers,
                repeat,
            } => Some((pressed, key, code, modifiers, repeat)),
            _ => None,
        });
        assert_eq!(
            keys,
            [
                (
                    true,
                    expected_key.clone(),
                    expected_code,
                    expected_mod,
                    false
                ),
                (
                    false,
                    expected_key,
                    expected_code,
                    Modifiers::empty(),
                    false
                ),
            ]
        );
    }

    // A FlagsChanged carrying a non-modifier keycode publishes modifiers
    // without throwing or emitting a bogus key event.
    view.flagsChanged(&flags_event(NSEventModifierFlags::Command, 0x00));
    let keys = take(&events, |event| match event {
        SurfaceEvent::Key { .. } => Some(()),
        _ => None,
    });
    assert_eq!(keys, []);
}

/// Calling `TextInputNotifier::reset()` (as focus transitions do) must keep
/// `NSTextInputContext::handleEvent:` inserting text for real `CGEvent`-backed
/// keyboard events, both when the context had no marked text and after
/// discarding an active CJK marked-text session (#5662).
fn reset_preserves_cg_event_text_insertion_before_and_after_marked_text() {
    use cocoa_ui::objc2_app_kit::NSResponder;
    use objc2_core_graphics::CGEvent;

    let mtm = marker();
    let (view, client) = view_over("");
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 200.0, 200.0), WindowStyle::empty());
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    let responder: &NSResponder = &view;
    assert!(window.native().makeFirstResponder(Some(responder)));
    // Headless tests do not order the window key, so activate the responder's
    // input context explicitly the way AppKit does when a window becomes key.
    let input_ctx = view
        .inputContext()
        .expect("InputView exposes an NSTextInputContext");
    input_ctx.activate();

    let cg_key_down = |key_code: u16| {
        use std::ptr::NonNull;

        use cocoa_ui::objc2_core_foundation::CFRetained;
        use objc2_core_graphics::CGEventSource;

        unsafe extern "C-unwind" {
            fn CGEventCreateKeyboardEvent(
                source: Option<&CGEventSource>,
                virtual_key: u16,
                key_down: bool,
            ) -> Option<NonNull<CGEvent>>;
        }

        // SAFETY: `CGEventCreateKeyboardEvent` returns a newly created +1
        // retained `CGEventRef` (or null), which `CFRetained::from_raw` owns.
        let cg = unsafe {
            CGEventCreateKeyboardEvent(None, key_code, true).map(|raw| CFRetained::from_raw(raw))
        }
        .expect("CoreGraphics builds a keyboard event");
        NSEvent::eventWithCGEvent(&cg).expect("AppKit wraps the keyboard event")
    };

    let notifier = view.text_input_notifier();
    // Resetting when unmarked must not break subsequent CGEvent-backed typing.
    notifier.reset();
    view.keyDown(&cg_key_down(0x00));
    assert_eq!(
        client.document(),
        "a",
        "CGEvent-backed keyDown after unmarked reset must still reach insertText:"
    );

    // Discarding an active marked-text session across Chinese, Japanese, and
    // Korean preedits must leave the input context active for subsequent typing.
    for (preedit, expected_after_reset) in [
        ("你好", "a你好a"),
        ("日本語", "a你好a日本語a"),
        ("한글", "a你好a日本語a한글a"),
    ] {
        let mark = NSString::from_str(preedit);
        let len = preedit.encode_utf16().count();
        // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
        unsafe {
            view.setMarkedText_selectedRange_replacementRange(
                &mark,
                NSRange::new(len, 0),
                NSRange::new(NOT_FOUND, 0),
            );
        }
        assert!(view.hasMarkedText());
        notifier.reset();
        assert!(!view.hasMarkedText());
        view.keyDown(&cg_key_down(0x00));
        assert_eq!(
            client.document(),
            expected_after_reset,
            "CGEvent-backed keyDown after discarding marked text '{preedit}' must still reach insertText:"
        );
    }
    input_ctx.deactivate();
    window.close();
}

/// `StreamTextInputClient` delivers `Key(pressed: true)` immediately before
/// `TextInput` (followed by `Key(pressed: false)` on `keyUp:`), lets unmarked
/// hardware `Enter`/`Backspace` reach the surface as real `Key` events with
/// modifiers intact, and routes CJK compositions without leaking orphan
/// `keyUp:` events (#5662).
#[expect(
    clippy::too_many_lines,
    reason = "covers printable keys, unmarked editing keys, and CJK compositions on one mounted InputView"
)]
fn stream_text_input_client_delivers_key_before_text_and_cjk_compositions() {
    use cocoa_ui::input::{Code, Key, Modifiers, NamedKey};
    use cocoa_ui::objc2_app_kit::NSResponder;
    use cocoa_ui::text_input::StreamTextInputClient;

    let mtm = marker();
    let view = InputView::new(mtm);
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 200.0, 200.0), WindowStyle::empty());
    let content: &NSView = &view;
    window.native().setContentView(Some(content));
    let responder: &NSResponder = &view;
    assert!(window.native().makeFirstResponder(Some(responder)));

    let events = Rc::new(RefCell::new(Vec::<SurfaceEvent>::new()));
    let deliver: Rc<dyn Fn(SurfaceEvent)> = {
        let events = Rc::clone(&events);
        Rc::new(move |event| events.borrow_mut().push(event))
    };
    view.set_event_handler({
        let deliver = Rc::clone(&deliver);
        move |event| deliver(event)
    });
    let client = Rc::new(StreamTextInputClient::new(
        deliver,
        || Some(Rect::new(10.0, 20.0, 2.0, 16.0)),
        &view,
    ));
    view.set_text_input_client(client);
    // Drain initial focus event.
    events.borrow_mut().clear();

    let key_event = |kind, flags, characters: &str, code| {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::ZERO,
            flags,
            0.0,
            window.native().windowNumber(),
            None,
            &NSString::from_str(characters),
            &NSString::from_str(characters),
            false,
            code,
        )
        .expect("a key event constructs")
    };

    // Unmarked printable key: `Key(pressed: true)` -> `TextInput` -> `Key(pressed: false)`.
    view.keyDown(&key_event(
        NSEventType::KeyDown,
        NSEventModifierFlags::empty(),
        "a",
        0x00,
    ));
    view.keyUp(&key_event(
        NSEventType::KeyUp,
        NSEventModifierFlags::empty(),
        "a",
        0x00,
    ));
    assert_eq!(
        events.take(),
        vec![
            SurfaceEvent::Key {
                pressed: true,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: Modifiers::empty(),
                repeat: false,
            },
            SurfaceEvent::TextInput("a".to_owned()),
            SurfaceEvent::Key {
                pressed: false,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: Modifiers::empty(),
                repeat: false,
            },
        ]
    );

    // Unmarked hardware Return & Backspace stay hardware `Key` events with modifiers intact.
    view.keyDown(&key_event(
        NSEventType::KeyDown,
        NSEventModifierFlags::Shift,
        "\r",
        0x24,
    ));
    view.keyUp(&key_event(
        NSEventType::KeyUp,
        NSEventModifierFlags::Shift,
        "\r",
        0x24,
    ));
    view.keyDown(&key_event(
        NSEventType::KeyDown,
        NSEventModifierFlags::Option,
        "\u{7f}",
        0x33,
    ));
    view.keyUp(&key_event(
        NSEventType::KeyUp,
        NSEventModifierFlags::Option,
        "\u{7f}",
        0x33,
    ));
    assert_eq!(
        events.take(),
        vec![
            SurfaceEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Enter),
                code: Code::Enter,
                modifiers: Modifiers::SHIFT,
                repeat: false,
            },
            SurfaceEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Enter),
                code: Code::Enter,
                modifiers: Modifiers::SHIFT,
                repeat: false,
            },
            SurfaceEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Backspace),
                code: Code::Backspace,
                modifiers: Modifiers::ALT,
                repeat: false,
            },
            SurfaceEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Backspace),
                code: Code::Backspace,
                modifiers: Modifiers::ALT,
                repeat: false,
            },
        ]
    );

    // CJK compositions across Chinese, Japanese, and Korean emit composition
    // lifecycle events and swallow composing keyDown + keyUp pairs.
    for (preedit, committed) in [
        ("nihao", "你好"),
        ("nihongo", "日本語"),
        ("hangeul", "한글"),
    ] {
        let mark = NSString::from_str(preedit);
        let len = preedit.encode_utf16().count();
        // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
        unsafe {
            view.setMarkedText_selectedRange_replacementRange(
                &mark,
                NSRange::new(len, 0),
                NSRange::new(NOT_FOUND, 0),
            );
        }
        // A key pressed while composing (e.g. candidate navigation) is
        // swallowed along with its release without emitting orphan key events.
        view.keyDown(&key_event(
            NSEventType::KeyDown,
            NSEventModifierFlags::empty(),
            "\u{F702}",
            0x7B,
        ));
        view.keyUp(&key_event(
            NSEventType::KeyUp,
            NSEventModifierFlags::empty(),
            "\u{F702}",
            0x7B,
        ));
        let commit = NSString::from_str(committed);
        // SAFETY: `NSString` is a valid `NSTextInputClient` text argument.
        unsafe {
            view.insertText_replacementRange(&commit, NSRange::new(NOT_FOUND, 0));
        }
        assert_eq!(
            events.take(),
            vec![
                SurfaceEvent::CompositionStart,
                SurfaceEvent::CompositionUpdate {
                    text: preedit.to_owned(),
                    caret: Some(preedit.len()),
                },
                SurfaceEvent::CompositionCommit(committed.to_owned()),
            ]
        );
    }

    window.close();
}

/// Hold the first lease across display ticks, retire it, then present
/// more frames than the drawable pool can hold on every resume.
fn a_presenter_resumes_after_idle_and_rejects_stale_frames() {
    use cocoa_ui::metal_presenter::MetalPresenter;
    use cocoa_ui::objc2_app_kit::{NSScreen, NSView};
    use cocoa_ui::objc2_foundation::{NSPoint, NSRect, NSSize};
    use cocoa_ui::objc2_quartz_core::CAMetalLayer;

    let mtm = marker();
    let main = NSScreen::screens(mtm)
        .iter()
        .next()
        .expect("the suite requires a real screen")
        .frame();
    let window = Window::new(
        mtm,
        Rect::new(main.origin.x + 40.0, main.origin.y + 40.0, 200.0, 200.0),
        WindowStyle::empty(),
    );
    let view = NSView::new(mtm);
    view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(200.0, 200.0)));
    let layer = CAMetalLayer::new();
    layer.setDrawableSize(cocoa_ui::objc2_core_foundation::CGSize::new(200.0, 200.0));
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    window.native().setContentView(Some(&view));
    window.native().orderFrontRegardless();

    let device = cocoa_ui::objc2_metal::MTLCreateSystemDefaultDevice().expect("Metal device");
    let frames = Rc::new(RefCell::new(Vec::new()));
    let presenter = MetalPresenter::new(
        &view,
        layer,
        {
            let frames = Rc::clone(&frames);
            Rc::new(move |frame| frames.borrow_mut().push(frame))
        },
        false,
    );
    presenter.set_device(&device);
    presenter.set_drawable_size(cocoa_ui::metal_presenter::drawable_size(200, 200));
    let ticks = Rc::new(Cell::new(0));
    let clock = cocoa_ui::display_link::FrameClock::new(mtm, {
        let ticks = ticks.clone();
        move || ticks.set(ticks.get() + 1)
    });
    clock.start(&view);
    let wait_ticks = || {
        let end = ticks.get() + 5;
        assert!(crate::harness::pump_main_until(2.0, || ticks.get() >= end));
    };
    let next = || {
        assert!(crate::harness::pump_main_until(2.0, || !frames
            .borrow()
            .is_empty()));
        assert_eq!(frames.borrow().len(), 1);
        frames.borrow_mut().pop().unwrap()
    };
    assert!(presenter.is_paused());
    assert!(presenter.preferred_frame_rate_range().is_some());
    presenter.set_paused(false);
    let stale = next();
    wait_ticks();
    assert!(
        frames.borrow().is_empty(),
        "lease did not apply backpressure"
    );
    presenter.advance_generation();
    assert!(stale.present().is_none());
    for round in 0..3 {
        presenter.set_paused(true);
        if round == 0 {
            // The paravirtual display stopped delivering Metal updates
            // after four seconds with no active display link.
            clock.set_paused(true);
            crate::harness::pump_main_until(4.0, || !frames.borrow().is_empty());
        } else {
            wait_ticks();
        }
        assert!(frames.borrow().is_empty(), "paused link issued a drawable");
        presenter.set_paused(false);
        for _ in 0..5 {
            let frame = next();
            assert!(frame.target_time() > 0.0);
            let receipt = frame.present().expect("present a current drawable");
            assert_eq!(receipt.generation(), presenter.generation());
        }
        clock.set_paused(false);
    }
    drop(presenter);
    wait_ticks();
    assert!(
        frames.borrow().is_empty(),
        "a dropped link delivered a frame"
    );
    window.close();
}

/// Checks a `MetalPresenter` on a `CAMetalLayer`-backed view in a window
/// outside every screen: construction is safe, an armed link delivers no
/// frame within a bounded run-loop window, and drop leaves nothing
/// queued.
fn a_presenter_on_a_screenless_window_delivers_nothing() {
    use cocoa_ui::metal_presenter::MetalPresenter;
    use cocoa_ui::objc2_app_kit::{NSScreen, NSView};
    use cocoa_ui::objc2_foundation::{NSPoint, NSRect, NSSize};
    use cocoa_ui::objc2_quartz_core::CAMetalLayer;

    let mtm = marker();
    // A frame whose origin lies to the right of every screen's extent.
    let offscreen = NSScreen::screens(mtm)
        .iter()
        .fold(0.0_f64, |right, screen| {
            let frame = screen.frame();
            right.max(frame.origin.x + frame.size.width)
        })
        + 10_000.0;
    let window = Window::new(
        mtm,
        Rect::new(offscreen, 0.0, 200.0, 200.0),
        WindowStyle::empty(),
    );
    let view = NSView::new(mtm);
    view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(200.0, 200.0)));
    let layer = CAMetalLayer::new();
    layer.setDrawableSize(cocoa_ui::objc2_core_foundation::CGSize::new(200.0, 200.0));
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    window.native().setContentView(Some(&view));

    let updates = Rc::new(Cell::new(0u32));
    let presenter = MetalPresenter::new(
        &view,
        layer,
        {
            let updates = Rc::clone(&updates);
            Rc::new(move |_| updates.set(updates.get() + 1))
        },
        false,
    );

    assert!(presenter.preferred_frame_rate_range().is_none());
    presenter.set_paused(false);
    crate::harness::pump_main_until(0.5, || false);
    assert_eq!(
        updates.get(),
        0,
        "a link hosted outside every screen delivered a frame"
    );
    drop(presenter);
    crate::harness::pump_main_until(0.3, || false);
    assert_eq!(updates.get(), 0, "a dropped link delivered a frame");
    window.close();
}

/// The `labelWithString:` factory allocs through `self` without running
/// `set_ivars`: `setFrameSize:` — delivered during the factory's own
/// layout — must not trip the debug initialized-ivars check, and every
/// later `ivars()` access must see the marked flag.
fn a_factory_label_survives_debug_ivar_checks() {
    let mtm = marker();
    let label = Label::label_with_string(mtm, "hello");
    label.set_text("world");
    assert!(label.source_text().is_some());
    label.set_line_limit(1);
}

/// The `AppKit` anchor the `UIKit` label now matches — the parity check for
/// water-rs/waterui#2718: inside a frame taller than the text, the ink a
/// label draws anchors at the top of its bounds, never vertically
/// centred. `cacheDisplay` is the view's offscreen raster, so the ink
/// rows it leaves name where the text went.
fn a_label_draws_its_text_at_the_top_of_an_oversized_frame() {
    let mtm = marker();
    let label = Label::label_with_string(mtm, "Hello 0");
    label.setTextColor(Some(&cocoa_ui::objc2_app_kit::NSColor::blackColor()));
    label.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(0.0, 0.0),
        cocoa_ui::objc2_foundation::NSSize::new(320.0, 240.0),
    ));
    let rep = label
        .bitmapImageRepForCachingDisplayInRect(label.bounds())
        .expect("a bitmap rep");
    label.cacheDisplayInRect_toBitmapImageRep(label.bounds(), &rep);
    // SAFETY: `bitmapData` answers `pixelsHigh * bytesPerRow` readable
    // bytes, RGBA8 premultiplied.
    let ink_rows = unsafe {
        let bytes = rep.bitmapData().cast::<u8>();
        let stride = usize::try_from(rep.bytesPerRow()).unwrap();
        let wide = usize::try_from(rep.pixelsWide()).unwrap();
        (0..usize::try_from(rep.pixelsHigh()).unwrap())
            .filter(|row| {
                (0..wide).any(|col| {
                    let px = bytes.add(row * stride + col * 4);
                    *px.add(3) > 100 && *px < 200 && *px.add(1) < 200 && *px.add(2) < 200
                })
            })
            .collect::<Vec<_>>()
    };
    assert!(!ink_rows.is_empty(), "the label drew no ink");
    let height = usize::try_from(rep.pixelsHigh()).unwrap();
    // The rep's row 0 is the frame's top edge in screen order.
    let last_ink_row = *ink_rows.last().unwrap();
    assert!(
        last_ink_row < height / 4,
        "the text's last ink row must sit in the frame's top quarter, saw row {last_ink_row} of {height}"
    );
}

/// Whether two rects share any area — the same positive-intersection test
/// `visibility::presentable` composes.
fn intersects(
    a: cocoa_ui::objc2_core_foundation::CGRect,
    b: cocoa_ui::objc2_core_foundation::CGRect,
) -> bool {
    let x = a.origin.x.max(b.origin.x);
    let y = a.origin.y.max(b.origin.y);
    (a.origin.x + a.size.width).min(b.origin.x + b.size.width) - x > 0.0
        && (a.origin.y + a.size.height).min(b.origin.y + b.size.height) - y > 0.0
}

/// `visibility::presentable` is the single gate the GPU and filtered
/// frame clocks consume: a windowed view answers `true` only while the
/// window presents, no ancestor hides or zeroes it, and the scroll clip
/// leaves some of it inside — and it flips back on reveal, reparent and
/// scroll, with no frame-size change involved. The clip assertions reuse
/// `observe_scroll_viewport` to prove the same scroll move wakes watchers.
fn a_windowed_view_is_presentable_until_clipped_or_hidden() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);

    let scroll = cocoa_ui::appkit::ScrollView::new(mtm, true, false);
    cocoa_ui::view::set_frame(&scroll, Rect::new(0.0, 0.0, 200.0, 200.0));
    host.add_subview(&scroll);
    scroll.set_document_extent(Size::new(200.0, 1000.0));
    let child = HostView::new(mtm, Rect::new(0.0, 800.0, 100.0, 50.0));
    let document = scroll
        .document_view()
        .expect("the scroll view carries a document");
    cocoa_ui::view::add_subview(&document, &child);

    // A windowless view — and a view in a hidden window — cannot present:
    // `window_presentable` gates first.
    assert!(!cocoa_ui::visibility::presentable(&child));
    window.order_front();
    host.layout_if_needed();
    scroll.layout_if_needed();
    assert!(
        scroll.viewport_size().width > 0.0 && scroll.viewport_size().height > 0.0,
        "clip view never got a viewport — got {:?}",
        scroll.viewport_size()
    );
    // A bare test process never receives `occlusionState == Visible` from
    // the window server (that needs a bundled application's GUI session),
    // so `presentable` stays `false` here even ordered front — the same
    // deferral an occluded real window takes. The geometry half the gate
    // composes — native `visibleRect` under the real clip chain — is what
    // the assertions below exercise.
    assert!(!cocoa_ui::visibility::presentable(&child));

    // Fully clipped below the 200pt viewport — the #1539 defect case.
    // `visibleRect` is the clip's bounds mapped into the child's space and
    // does NOT intersect the child's own bounds, so the honest test is the
    // intersection — the same one `presentable` composes.
    let visible = child.visibleRect();
    assert!(
        !intersects(visible, child.bounds()),
        "fully clipped child should have no own-bounds area inside the clip: {visible:?}",
    );

    // The same scroll move wakes a viewport observation — the bridge the
    // components' `scroll_watch` reuses — with no frame-size change.
    let scroll_fires = Rc::new(Cell::new(0));
    let _observation = cocoa_ui::scroll::observe_scroll_viewport(&scroll.clone().into_super(), {
        let scroll_fires = Rc::clone(&scroll_fires);
        move || scroll_fires.set(scroll_fires.get() + 1)
    });
    scroll.scroll_to(cocoa_ui::Point::new(0.0, 750.0));
    scroll.layout_if_needed();
    let visible = child.visibleRect();
    assert!(
        intersects(visible, child.bounds()),
        "scrolled-in child has no own-bounds area inside the clip: {visible:?}",
    );
    assert!(
        scroll_fires.get() >= 1,
        "clip-view bounds change never fired"
    );

    // Hidden then detached ancestors empty the visible area again.
    cocoa_ui::view::set_hidden(&scroll, true);
    assert!(!cocoa_ui::visibility::presentable(&child));
    cocoa_ui::view::set_hidden(&scroll, false);
    cocoa_ui::view::remove_from_superview(&child);
    assert!(!cocoa_ui::visibility::presentable(&child));

    window.close();
}

/// The typed-owned wake: `VisibilityWatch` registers the one closure on
/// every observable ancestor, `refresh` detaches the old chain's tokens
/// before binding the new one — so a reparent's previous ancestors can
/// never reach the handler — and dropping the watch stops delivery
/// entirely. A plain `NSView` ancestor with no emitter stays
/// unobserved: mutating its notification flags is unsound under shared
/// leaves, so a host reports its changes through `updateVisibility`
/// instead — the watch must neither subscribe to it nor touch its
/// posting flags.
fn ancestor_emissions_reach_a_descendants_subscribed_wake() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    window.order_front();

    let child = HostView::new(mtm, Rect::new(0.0, 0.0, 100.0, 50.0));
    host.add_subview(&child);

    let fires = Rc::new(Cell::new(0));
    let wake: Rc<dyn Fn()> = Rc::new({
        let fires = Rc::clone(&fires);
        move || fires.set(fires.get() + 1)
    });
    let watch = cocoa_ui::visibility::VisibilityWatch::new(&child, wake);
    let before = fires.get();
    cocoa_ui::view::set_hidden(&host, true);
    assert_eq!(fires.get() - before, 1);
    let before = fires.get();
    cocoa_ui::view::set_hidden(&host, false);
    assert_eq!(fires.get() - before, 1);

    // A reparent emits its own `didMoveToSuperview`/`didMoveToWindow`
    // wakes on the child; the refresh that follows detaches the old
    // chain's tokens — an emission on a former ancestor can no longer
    // reach the handler — and binds the new one. `other` stays a
    // detached sibling so `host` genuinely leaves the chain.
    cocoa_ui::view::remove_from_superview(&child);
    let other = HostView::new(mtm, Rect::new(0.0, 0.0, 100.0, 50.0));
    other.add_subview(&child);
    watch.refresh(&child);
    let before = fires.get();
    other.visibility_emitter().emit();
    assert_eq!(fires.get() - before, 1);
    let before = fires.get();
    host.visibility_emitter().emit();
    assert_eq!(
        fires.get() - before,
        0,
        "an ancestor the watch detached still delivered a wake"
    );

    // A foreign (non-`CocoaUi`) ancestor publishes nothing the watch can
    // subscribe to — per-watch flag mutation was unsound — so its frame
    // change must NOT reach the wake and its posting flags must stay
    // untouched; the host reports those changes through the explicit
    // `updateVisibility` contract.
    // SAFETY: `initWithFrame:` on a fresh `NSView` allocation on the main
    // thread.
    let plain: Retained<NSView> = unsafe {
        msg_send![mtm.alloc::<NSView>(), initWithFrame: NSRect::new(Point::new(0.0, 0.0).into(), Size::new(200.0, 200.0).into())]
    };
    host.add_subview(&plain);
    cocoa_ui::view::remove_from_superview(&child);
    cocoa_ui::view::add_subview(&plain, &child);
    let posted_frame = plain.postsFrameChangedNotifications();
    let posted_bounds = plain.postsBoundsChangedNotifications();
    watch.refresh(&child);
    let before = fires.get();
    plain.setFrameSize(Size::new(180.0, 200.0).into());
    assert_eq!(
        fires.get() - before,
        0,
        "a foreign ancestor's frame change must not wake a descendant — hosts call updateVisibility"
    );
    // `AppKit` itself enables posting on windowed views — the watch's
    // contract is only that it leaves the flags exactly as it found
    // them.
    assert_eq!(
        (
            plain.postsFrameChangedNotifications(),
            plain.postsBoundsChangedNotifications()
        ),
        (posted_frame, posted_bounds),
        "the watch mutated a foreign ancestor's posting flags"
    );
    // The host-side contract: emitting on a mounted `CocoaUi` root — the
    // call `waterui_apple_update_visibility` performs — still reaches
    // the wake through the foreign layer.
    let before = fires.get();
    host.visibility_emitter().emit();
    assert_eq!(fires.get() - before, 1);

    drop(watch);
    let before = fires.get();
    plain.setFrameSize(Size::new(200.0, 200.0).into());
    other.visibility_emitter().emit();
    assert_eq!(
        fires.get() - before,
        0,
        "a dropped watch kept receiving wakes"
    );

    window.close();
}

/// The case the old harness excluded: `-[NSWindow initWithContentRect:]`
/// throws `NSInternalInconsistency` off `pthread_main`, so a real `NSWindow`
/// could only exist once the suite moved to the true main thread. A fresh
/// window is hidden, keeps the style it was handed, and reports the content
/// area it was asked for. `FULL_SCREEN` is `AppKit`'s own state bit, not a
/// part to request, so the style goes in without it.
fn a_window_starts_hidden_with_the_requested_style() {
    let mtm = marker();
    let style = WindowStyle::all() - WindowStyle::FULL_SCREEN;
    let window = Window::new(mtm, Rect::new(100.0, 100.0, 480.0, 320.0), style);
    assert!(!window.is_visible());
    assert!(!window.is_fullscreen());
    assert_eq!(window.style_mask(), style);
    assert_eq!(window.content_rect().size, Size::new(480.0, 320.0));
    window.close();
}

/// `close()` must route through `windowWillClose:` — the notification the
/// kit's delegate observes — so the installed `on_close` handler runs.
fn closing_a_window_fires_on_close() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::ZERO, WindowStyle::TITLED | WindowStyle::CLOSABLE);
    let closed = Rc::new(Cell::new(false));
    window.on_close({
        let closed = Rc::clone(&closed);
        move || closed.set(true)
    });
    window.close();
    assert!(
        closed.get(),
        "windowWillClose: never reached the on_close handler"
    );
}

/// Wrapper forwarding: property setters must land on the native `NSWindow`,
/// notifications must reach the `on_*` handlers, and a `HostView` installed
/// as content must report the window it lives in.
fn the_wrapper_forwards_title_level_size_and_content() {
    let mtm = marker();
    let window = Window::new(
        mtm,
        Rect::new(0.0, 0.0, 400.0, 300.0),
        WindowStyle::all() - WindowStyle::FULL_SCREEN,
    );

    window.set_title("native suite");
    assert_eq!(window.native().title().to_string(), "native suite");

    window.set_level(WindowLevel::Floating);
    assert_eq!(window.level(), Some(WindowLevel::Floating));
    window.set_level(WindowLevel::Normal);
    assert_eq!(window.level(), Some(WindowLevel::Normal));

    window.set_content_min_size(Size::new(200.0, 150.0));
    assert_eq!(window.content_min_size(), Size::new(200.0, 150.0));

    let resized = Rc::new(Cell::new(false));
    window.on_resize({
        let resized = Rc::clone(&resized);
        move || resized.set(true)
    });
    window.set_content_rect(Rect::new(0.0, 0.0, 500.0, 350.0), false);
    assert!(
        resized.get(),
        "windowDidResize: never reached the on_resize handler"
    );
    assert_eq!(window.content_rect().size, Size::new(500.0, 350.0));

    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    assert!(cocoa_ui::view::has_window(&host));
    let reported = cocoa_ui::view::window(&host).expect("a hosted view reports its window");
    assert!(std::ptr::eq(&raw const *reported, window.native()));

    window.close();
}

/// The native raster pass reads the live layer tree without claiming it:
/// two cached `ViewCapture`s bound to nested views run child→parent
/// capture cycles, and after each the views report the same superview,
/// sibling order, superlayer, frame, and hidden flag as before — and
/// they keep answering them after both cached raster frames are released
/// on a later main-queue turn. This is the nested-capture shape the
/// containment contract exists for.
#[allow(clippy::too_many_lines)] // The nested fixture plus the containment contract it checks.
fn a_capture_preserves_containment_and_survives_release() {
    use std::rc::Rc;

    use cocoa_ui::capture::ViewCapture;
    use cocoa_ui::objc2_app_kit::{NSColor, NSView};
    use cocoa_ui::objc2_foundation::NSSize;

    let mtm = marker();
    // AppKit only materializes the layer hierarchy under a window: a
    // detached view tree leaves `layer.superlayer` unwired, so the
    // containment-restore contract needs a real host window.
    let window = Window::new(
        mtm,
        Rect::new(0.0, 0.0, 400.0, 400.0),
        WindowStyle::all() - WindowStyle::FULL_SCREEN,
    );
    let parent = NSView::new(mtm);
    parent.setFrameSize(NSSize::new(400.0, 400.0));
    parent.setWantsLayer(true);
    window.native().setContentView(Some(&parent));
    window.native().orderFrontRegardless();
    crate::harness::pump_main_turn();

    let content = NSView::new(mtm);
    content.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(8.0, 40.0),
        NSSize::new(200.0, 200.0),
    ));
    content.setWantsLayer(true);
    content
        .layer()
        .expect("a wanted layer exists")
        .setBackgroundColor(Some(&NSColor::blueColor().CGColor()));
    // A non-identity transform is the preservation case. AppKit owns the
    // backing layer's transform and re-syncs it from `frameRotation`
    // during layout, so the fixture uses the view-level rotation the
    // platform persists rather than a raw `CATransform3D` AppKit would
    // revert on the next layout pass — the claim's restore must coexist
    // with that, not fight it.
    content.setFrameRotation(30.0);
    let label = Label::new(mtm);
    label.set_text("capture-claim");
    label.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(4.0, 8.0),
        NSSize::new(160.0, 24.0),
    ));
    content.addSubview(&label);
    // The nested claim: a second capturable subtree inside `content`.
    let child = NSView::new(mtm);
    child.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(20.0, 60.0),
        NSSize::new(120.0, 120.0),
    ));
    child.setWantsLayer(true);
    child
        .layer()
        .expect("a wanted layer exists")
        .setBackgroundColor(Some(&NSColor::orangeColor().CGColor()));
    let child_label = Label::new(mtm);
    child_label.set_text("nested");
    child_label.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(4.0, 8.0),
        NSSize::new(100.0, 24.0),
    ));
    child.addSubview(&child_label);
    content.addSubview(&child);
    parent.addSubview(&content);
    let sibling = NSView::new(mtm);
    sibling.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(8.0, 280.0),
        NSSize::new(40.0, 40.0),
    ));
    parent.addSubview(&sibling);
    // Let AppKit's layout pass wire the view hierarchy into the layer
    // hierarchy before the snapshots the claim will be held to.
    crate::harness::pump_main_turn();

    let frame = content.frame();
    let layer_transform = content.layer().expect("a wanted layer exists").transform();
    let child_frame = child.frame();

    let target = crate::harness::capture_target();
    let content_capture = Rc::new(ViewCapture::new(mtm, content.clone()));
    content_capture.set_on_redraw(|| {});
    let child_capture = Rc::new(ViewCapture::new(mtm, child.clone()));
    child_capture.set_on_redraw(|| {});

    // Everything the tree must keep through a capture: superview and
    // ordered siblings, the model layer's own superlayer, geometry, and
    // the full transform — checked after every cycle and again after
    // both cached raster frames are released.
    let check = || {
        let restored_parent = cocoa_ui::view::superview(&content)
            .expect("the capture left the view detached from its parent");
        assert!(std::ptr::eq(
            &raw const *restored_parent,
            &raw const *parent
        ));
        let order = parent.subviews();
        assert_eq!(order.count(), 2);
        assert!(std::ptr::eq(
            &raw const *order.objectAtIndex(0),
            &raw const *content
        ));
        assert!(std::ptr::eq(
            &raw const *order.objectAtIndex(1),
            &raw const *sibling
        ));
        let child_parent =
            cocoa_ui::view::superview(&child).expect("the nested capture left the child detached");
        assert!(std::ptr::eq(&raw const *child_parent, &raw const *content));
        let content_order = content.subviews();
        assert_eq!(content_order.count(), 2);
        assert!(std::ptr::eq(
            &raw const *content_order.objectAtIndex(0),
            std::ptr::from_ref(&*label).cast()
        ));
        assert!(std::ptr::eq(
            &raw const *content_order.objectAtIndex(1),
            &raw const *child
        ));
        let child_order = child.subviews();
        assert_eq!(child_order.count(), 1);
        assert!(std::ptr::eq(
            &raw const *child_order.objectAtIndex(0),
            std::ptr::from_ref(&*child_label).cast()
        ));
        assert_eq!(content.frame(), frame);
        assert_eq!(child.frame(), child_frame);
        assert!(
            (content.frameRotation() - 30.0).abs() < 1e-6,
            "the capture must preserve the view's rotation"
        );
        let actual_transform = content.layer().expect("a wanted layer exists").transform();
        assert!(
            actual_transform.equal_to_transform(layer_transform),
            "the capture must preserve the layer's full transform: {actual_transform:?} vs {layer_transform:?}"
        );
        assert!(
            content
                .layer()
                .is_some_and(|layer| layer.superlayer().is_some()),
            "the model layer must keep its superlayer"
        );
        assert!(
            child
                .layer()
                .is_some_and(|layer| layer.superlayer().is_some()),
            "the nested model layer must keep its superlayer"
        );
        assert!(!content.isHidden());
    };

    // Three nested cycles: child capture first, then the enclosing
    // content capture — each against the same cached raster frames, each
    // proven by its own completed, successful fence.
    for _cycle in 0..3 {
        let (flag, complete) = crate::harness::fence_flag();
        child_capture.capture(&target, 0, complete);
        crate::harness::await_fence(&flag, "child");
        let (flag, complete) = crate::harness::fence_flag();
        content_capture.capture(&target, 0, complete);
        crate::harness::await_fence(&flag, "content");
        check();
    }

    // A tree outside a window's render context may rasterize an empty
    // frame on a host without an app compositor, so pixel fidelity is
    // proven by the detached arm below; this arm proves the capture
    // completed and the whole containment contract survived it.

    // Releasing the cached raster frames must not invalidate the layers
    // they drew: on the next real main-queue turn both trees answer,
    // still attached, and tear down normally.
    content_capture.shutdown();
    child_capture.shutdown();
    drop(content_capture);
    drop(child_capture);
    crate::harness::pump_main_turn();
    check();

    content.removeFromSuperview();
    sibling.removeFromSuperview();
    parent.removeFromSuperview();
    window.close();
}

/// Capturing a view with no superview is supported — no containment is
/// disturbed, the frame still renders real content, and teardown after
/// the cached raster frame's release stays clean.
fn a_detached_capture_renders_and_teardown_stays_clean() {
    use std::rc::Rc;

    use cocoa_ui::capture::ViewCapture;
    use cocoa_ui::objc2_app_kit::{NSColor, NSView};
    use cocoa_ui::objc2_foundation::{NSPoint, NSRect, NSSize};

    let mtm = marker();
    let content = NSView::new(mtm);
    content.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(200.0, 200.0),
    ));
    content.setWantsLayer(true);
    content
        .layer()
        .expect("a wanted layer exists")
        .setBackgroundColor(Some(&NSColor::orangeColor().CGColor()));
    let label = Label::new(mtm);
    // A contrasting glyph color so the readback can tell real label
    // rendering from a flat filled frame.
    label.setTextColor(Some(&NSColor::whiteColor()));
    label.set_text("detached");
    label.setWantsLayer(true);
    label.setFrame(NSRect::new(
        NSPoint::new(4.0, 60.0),
        NSSize::new(150.0, 24.0),
    ));
    content.addSubview(&label);

    // A parentless view gets no window update cycle, so a brief window
    // residency rasterizes the label's text into its backing layer
    // first — the capture composites `layer.contents`, which only a
    // real display pass fills — before the view detaches again.
    {
        let window = Window::new(
            mtm,
            Rect::new(0.0, 0.0, 200.0, 200.0),
            WindowStyle::all() - WindowStyle::FULL_SCREEN,
        );
        let host = NSView::new(mtm);
        host.setFrameSize(NSSize::new(200.0, 200.0));
        host.setWantsLayer(true);
        window.native().setContentView(Some(&host));
        host.addSubview(&content);
        window.native().orderFrontRegardless();
        crate::harness::pump_main_turn();
        content.removeFromSuperview();
        window.close();
    }

    assert!(cocoa_ui::view::superview(&content).is_none());

    let target = crate::harness::capture_target();
    let capture = Rc::new(ViewCapture::new(mtm, content.clone()));
    capture.set_on_redraw(|| {});
    let (flag, complete) = crate::harness::fence_flag();
    capture.capture(&target, 0, complete);
    assert!(
        cocoa_ui::view::superview(&content).is_none(),
        "a detached capture must not invent a parent"
    );
    crate::harness::await_fence(&flag, "detached");

    let texels = crate::harness::readback(&target);
    assert!(
        crate::harness::count_pixels(&texels, [0, 110, 220, 255], [60, 200, 255, 255]) > 5_000,
        "a detached capture must render the view's own color"
    );
    assert!(
        crate::harness::count_pixels(&texels, [220, 220, 220, 255], [255, 255, 255, 255]) > 20,
        "a detached capture must render real label glyphs"
    );

    capture.shutdown();
    drop(capture);
    crate::harness::pump_main_turn();
    let _layer = content.layer(); // crashes on an invalidated layer
    label.removeFromSuperview();
}

/// A normally-hidden subtree — the shape a filter-owned source actually
/// has — must still rasterize: the capture un-hides the root inside the
/// single transaction, reads the revealed tree, and re-hides before the
/// sole commit, so the flag never leaves `true` and the pixels still
/// land.
fn a_hidden_capture_renders_without_revealing() {
    use std::rc::Rc;

    use cocoa_ui::capture::ViewCapture;
    use cocoa_ui::objc2_app_kit::{NSColor, NSView};
    use cocoa_ui::objc2_foundation::{NSPoint, NSRect, NSSize};

    let mtm = marker();
    let content = NSView::new(mtm);
    content.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(200.0, 200.0),
    ));
    content.setWantsLayer(true);
    content
        .layer()
        .expect("a wanted layer exists")
        .setBackgroundColor(Some(&NSColor::orangeColor().CGColor()));
    let label = Label::new(mtm);
    label.setTextColor(Some(&NSColor::whiteColor()));
    label.set_text("hidden");
    label.setWantsLayer(true);
    label.setFrame(NSRect::new(
        NSPoint::new(4.0, 60.0),
        NSSize::new(150.0, 24.0),
    ));
    content.addSubview(&label);

    // A contrasting band so the readback can see the label's frame,
    // not just its glyphs.
    label
        .layer()
        .expect("a wanted layer exists")
        .setBackgroundColor(Some(&NSColor::systemYellowColor().CGColor()));

    // Same backing-fill trick as the detached arm: a brief window
    // residency rasterizes the label into its layer contents first.
    {
        let window = Window::new(
            mtm,
            Rect::new(0.0, 0.0, 200.0, 200.0),
            WindowStyle::all() - WindowStyle::FULL_SCREEN,
        );
        let host = NSView::new(mtm);
        host.setFrameSize(NSSize::new(200.0, 200.0));
        host.setWantsLayer(true);
        window.native().setContentView(Some(&host));
        host.addSubview(&content);
        window.native().orderFrontRegardless();
        crate::harness::pump_main_turn();
        content.removeFromSuperview();
        window.close();
    }

    // A pending layout the pass must absorb: the root already resized,
    // so the label's autoresizing only applies when layout runs inside
    // the transaction — a wider label frame afterwards proves the
    // collected geometry and the draw both saw the post-layout tree.
    label.setAutoresizingMask(cocoa_ui::objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
    content.setFrameSize(NSSize::new(300.0, 200.0));
    content.setNeedsLayout(true);

    // The hidden filter-owned-root case: hidden before the capture ever
    // runs.
    content.setHidden(true);

    let target = crate::harness::capture_target();
    let capture = Rc::new(ViewCapture::new(mtm, content.clone()));
    capture.set_on_redraw(|| {});
    let (flag, complete) = crate::harness::fence_flag();
    capture.capture(&target, 0, complete);
    // The reveal lived and died inside one transaction: the flag is
    // already restored when `capture` returns — nothing was committed
    // while the tree was un-hidden.
    assert!(
        content.isHidden(),
        "a hidden root must be re-hidden before the capture commits"
    );
    crate::harness::await_fence(&flag, "hidden");
    assert!(
        content.isHidden(),
        "the flag must stay set after the frame settles"
    );
    // The autoresized label widens only when the pending layout runs:
    // the right margin 200 - 4 - 150 = 46 is preserved, so the
    // post-layout width is 300 - 4 - 46 = 250.
    assert!(
        (label.frame().size.width - 250.0).abs() < 1.0,
        "the pending layout must have run inside the capture: {:?}",
        label.frame()
    );

    let texels = crate::harness::readback(&target);
    assert!(
        crate::harness::count_pixels(&texels, [0, 110, 220, 255], [60, 200, 255, 255]) > 5_000,
        "a hidden root must still rasterize its own color"
    );
    assert!(
        crate::harness::count_pixels(&texels, [0, 180, 180, 255], [120, 255, 255, 255]) > 1_000,
        "the raster must come from the post-layout tree: the label's widened band"
    );

    capture.shutdown();
    drop(capture);
    crate::harness::pump_main_turn();
    label.removeFromSuperview();
}

/// A view hosted in `cocoa_ui::bitmap::capture_window` is never ordered on
/// screen (`!window.isVisible()`), yet `AppKit` controls inside it (`Button`,
/// `Toggle`, `Slider`, `Progress`) must draw their active key-window accent
/// appearance rather than inactive gray.
fn capture_window_draws_controls_with_active_key_appearance() {
    use crate::harness::{await_fence, capture_target, count_pixels, fence_flag, readback};
    use cocoa_ui::appkit::toggle::{Kind, Toggle};
    use cocoa_ui::appkit::{Button, Progress, Slider};
    use cocoa_ui::bitmap::capture_window;
    use cocoa_ui::capture::ViewCapture;
    use cocoa_ui::objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua, NSBezelStyle, NSColor,
    };
    use cocoa_ui::progress::ProgressVariant;
    use cocoa_ui::view::{add_subview, prepare_for_capture, retain_base, set_frame};

    let mtm = marker();
    let window = capture_window(mtm, Size::new(200.0, 200.0), None);
    assert!(
        !window.isVisible(),
        "capture_window must never order onto the screen"
    );
    assert!(
        window.isKeyWindow() && window.isMainWindow(),
        "capture_window reports key and main state for offscreen control rendering"
    );
    // SAFETY: `NSAppearanceNameAqua` is an AppKit string constant.
    let aqua = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua })
        .expect("system Aqua appearance exists");
    window.setAppearance(Some(&aqua));

    let content = window
        .contentView()
        .expect("capture_window has a content view");
    content.setWantsLayer(true);

    let button = Button::new(mtm);
    button.set_bordered(true);
    button.set_bezel_style(NSBezelStyle::FlexiblePush);
    button.set_bezel_color(Some(&NSColor::systemBlueColor()));
    button.set_title("Action");
    set_frame(&button, Rect::new(10.0, 10.0, 100.0, 28.0));
    add_subview(&content, &button);

    let toggle = Toggle::new(mtm, Kind::Switch, true);
    set_frame(toggle.control(), Rect::new(10.0, 50.0, 60.0, 24.0));
    add_subview(&content, toggle.control());

    let slider = Slider::new(mtm);
    slider.set_range(0.0, 1.0);
    slider.set_value(0.65, None);
    set_frame(&slider, Rect::new(10.0, 90.0, 140.0, 24.0));
    add_subview(&content, &slider);

    let progress = Progress::new(mtm);
    progress.set_variant(ProgressVariant::Linear);
    progress.set_indeterminate(false);
    progress.set_range(0.0, 1.0);
    progress.set_value(0.65);
    set_frame(&progress, Rect::new(10.0, 130.0, 140.0, 16.0));
    add_subview(&content, &progress);

    prepare_for_capture(&content);

    for (name, control_view) in [
        ("button", &*button as &NSView),
        ("switch", toggle.control()),
        ("slider", &*slider as &NSView),
        ("progress", &*progress as &NSView),
    ] {
        let target = capture_target();
        let capture = Rc::new(ViewCapture::new(mtm, retain_base(control_view)));
        capture.set_on_redraw(|| {});
        let (flag, complete) = fence_flag();
        capture.capture(&target, 0, complete);
        await_fence(&flag, name);
        let texels = readback(&target);
        // `capture_target` is BGRA8Unorm: active accent blue has B >= 180 and R <= 100.
        let active_blue = count_pixels(&texels, [180, 80, 0, 200], [255, 220, 100, 255]);
        assert!(
            active_blue > 50,
            "{name} inside capture_window must render with active accent blue pixels, got {active_blue}"
        );
        capture.shutdown();
    }
}

/// A prominent `NSBezelStyle::Glass` button (`bezelColor != nil`) in an active
/// capture window mounts a `CASDFLayer` with `compositingFilter = "destIn"`
/// that outputs zero alpha in `CALayer.renderInContext:` / `cacheDisplayInRect:`.
/// In-process capture must suppress `CASDFLayer` descendants during the raster
/// so the ancestor white background remains `(255, 255, 255, 255)` rather than
/// being zeroed to `(0, 0, 0, 0)`.
fn capture_preserves_background_behind_prominent_glass_button() {
    use std::slice::from_raw_parts;

    use cocoa_ui::appkit::Button;
    use cocoa_ui::bitmap::capture_window;
    use cocoa_ui::capture::ViewCapture;
    use cocoa_ui::objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua, NSBezelStyle, NSColor,
    };
    use cocoa_ui::view::{
        add_subview, bitmap_rep_for_caching_display, cache_display, prepare_for_capture, set_frame,
    };

    use crate::harness::{await_fence, capture_target, count_pixels, fence_flag, readback};

    let mtm = marker();
    let window = capture_window(mtm, Size::new(220.0, 80.0), None);
    // SAFETY: `NSAppearanceNameAqua` is an AppKit string constant.
    let aqua = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua })
        .expect("system Aqua appearance exists");
    window.setAppearance(Some(&aqua));

    let content = window
        .contentView()
        .expect("capture_window has a content view");
    content.setWantsLayer(true);
    content
        .layer()
        .expect("content view is layer-backed")
        .setBackgroundColor(Some(&NSColor::whiteColor().CGColor()));

    let button = Button::new(mtm);
    button.set_bordered(true);
    button.set_bezel_style(NSBezelStyle::Glass);
    button.set_bezel_color(Some(&NSColor::systemBlueColor()));
    button.set_title("Continue");
    set_frame(&button, Rect::new(50.0, 24.0, 120.0, 32.0));
    add_subview(&content, &button);

    prepare_for_capture(&content);

    // 1. Verify `ViewCapture` (`CALayer.renderInContext:` path) preserves the white background.
    let target = capture_target();
    let capture = Rc::new(ViewCapture::new(mtm, content.clone()));
    capture.set_on_redraw(|| {});
    let (flag, complete) = fence_flag();
    capture.capture(&target, 0, complete);
    await_fence(&flag, "prominent_glass_button");
    let texels = readback(&target);
    let white_bg = count_pixels(&texels, [250, 250, 250, 250], [255, 255, 255, 255]);
    assert!(
        white_bg > 100_000,
        "ViewCapture must preserve the white ancestor background behind a prominent glass button, got {white_bg} white texels"
    );
    capture.shutdown();

    // 2. Verify `cache_display` (`cacheDisplayInRect:toBitmapImageRep:` path) also preserves the white background.
    let rep = bitmap_rep_for_caching_display(&content).expect("a bitmap rep");
    cache_display(&content, &rep);
    // SAFETY: `bitmapData` points to at least 4 readable RGBA8 bytes at `(0, 0)`.
    let top_left = unsafe { from_raw_parts(rep.bitmapData(), 4) };
    assert_eq!(
        top_left,
        [255, 255, 255, 255],
        "cache_display must preserve the white ancestor background at (0, 0), got {top_left:?}"
    );
}

/// The test-only in-process `Core Animation` render server captures real
/// `CASDFLayer`/`CABackdropLayer` glass pixels (`NSBezelStyle::Glass` with
/// `bezelColor`) and preserves top-down layout and right-side-up text without
/// ordering any window on screen (`!window.isVisible()`, `!NSApp.isActive()`).
fn render_server_captures_glass_and_orientation_without_windows() {
    use cocoa_ui::ColorScheme;
    use cocoa_ui::appkit::{Button, HostView};
    use cocoa_ui::bitmap::{
        capture_window, render_layer_via_render_server, set_window_color_scheme,
    };
    use cocoa_ui::objc2_app_kit::{NSApplication, NSBezelStyle, NSColor, NSView};
    use cocoa_ui::view::{add_subview, layer, prepare_for_capture, set_frame};

    let mtm = marker();
    let app = NSApplication::sharedApplication(mtm);
    assert!(
        !app.isActive(),
        "headless render-server test must never activate the application"
    );

    let size = Size::new(260.0, 140.0);
    let window = capture_window(mtm, size, None);
    assert!(
        !window.isVisible(),
        "capture_window must never order onto the screen"
    );
    set_window_color_scheme(&window, ColorScheme::Light);

    let content = window
        .contentView()
        .expect("capture_window has a content view");
    content.setWantsLayer(true);

    // Flipped host view: top half (y = 0..70) is red with a prominent glass button,
    // bottom half (y = 70..140) is green.
    let host = HostView::new(mtm, Rect::new(0.0, 0.0, 260.0, 140.0));
    add_subview(&content, &host);

    let add_band = |y: f64, color: &NSColor| {
        let band = NSView::new(mtm);
        band.setWantsLayer(true);
        set_frame(&band, Rect::new(0.0, y, 260.0, 70.0));
        band.layer()
            .expect("band is layer-backed")
            .setBackgroundColor(Some(&color.CGColor()));
        add_subview(&host, &band);
    };
    add_band(0.0, &NSColor::systemRedColor());
    add_band(70.0, &NSColor::systemGreenColor());

    let button = Button::new(mtm);
    button.set_bordered(true);
    button.set_bezel_style(NSBezelStyle::Glass);
    button.set_bezel_color(Some(&NSColor::systemBlueColor()));
    button.set_title("Prominent");
    set_frame(&button, Rect::new(40.0, 18.0, 180.0, 34.0));
    add_subview(&host, &button);

    prepare_for_capture(&host);
    let host_layer = layer(&host).expect("host view is layer-backed");

    // Run twice to prove repeated captures on the same hierarchy stay clean.
    let mut pixels = Vec::new();
    for _ in 0..2 {
        pixels = render_layer_via_render_server(&host_layer, 2.0, 520, 280)
            .expect("in-process CARenderServer capture must succeed");
    }
    assert!(
        !window.isVisible() && !app.isActive(),
        "render-server capture must keep the window offscreen and the app inactive"
    );

    let pixel_at = |x: usize, y: usize| -> [u8; 4] {
        let offset = (y * 520 + x) * 4;
        [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ]
    };
    let top_px = pixel_at(4, 4);
    assert!(
        top_px[0] > 200 && top_px[1] < 110 && top_px[2] < 110 && top_px[3] == 255,
        "top-left pixel must be red (top-down orientation), got {top_px:?}"
    );
    let bottom_px = pixel_at(4, 275);
    assert!(
        bottom_px[1] > 150 && bottom_px[0] < 110 && bottom_px[2] < 120 && bottom_px[3] == 255,
        "bottom-left pixel must be green (top-down orientation), got {bottom_px:?}"
    );

    // Count active blue glass fill and bright vibrant-white glyph pixels inside the button rect.
    // On macOS 27, Liquid Glass composites prominent button titles with cool-white vibrancy
    // over `systemBlueColor()`, so glyph cores sit around R >= 180, G >= 200, B >= 220.
    let mut glass_blue = 0usize;
    let mut white_glyph = 0usize;
    for y in 36..104 {
        for x in 80..440 {
            let [r, g, b, a] = pixel_at(x, y);
            if a >= 200 && b >= 180 && g >= 70 && r <= 100 {
                glass_blue += 1;
            }
            if a >= 200 && r >= 180 && g >= 200 && b >= 220 {
                white_glyph += 1;
            }
        }
    }
    assert!(
        glass_blue > 5_000,
        "prominent glass button must render real compositor blue glass fill, got {glass_blue}"
    );
    assert!(
        white_glyph > 100,
        "prominent glass button must render crisp white title glyphs, got {white_glyph}"
    );
}

/// A text field in a never-ordered window: `begin_editing` brings up the
/// shared field editor, `set_selected_range`/`replace_range` act on it
/// through the native edit path — the change handler observes each splice,
/// the caret lands after inserted text and the editor's undo manager
/// restores the pre-edit text through the same notification.
fn a_fields_edit_path_carries_selection_undo_and_change() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    let field = TextField::new(mtm, None);
    cocoa_ui::view::set_frame(&field, Rect::new(10.0, 10.0, 200.0, 24.0));
    host.add_subview(&field);
    field.setStringValue(&NSString::from_str("hé😀b"));

    assert!(
        field.selected_range().is_none(),
        "an unedited field reports no selection"
    );
    assert!(
        field.begin_editing(),
        "selectText: produced no field editor"
    );
    let editor = field.field_editor().expect("the field editor is live");

    let changes = Rc::new(RefCell::new(Vec::<String>::new()));
    field.on_change({
        let changes = Rc::clone(&changes);
        move |field| changes.borrow_mut().push(field.string())
    });

    // UTF-16 units: h=1 é=1 =1 😀=2 b=1 — 😀 spans units 2..4.
    field.set_selected_range(NSRange::new(2, 2));
    assert_eq!(field.selected_range(), Some(NSRange::new(2, 2)));

    field.replace_range(NSRange::new(2, 2), &NSString::from_str("X"));
    assert_eq!(field.string(), "héXb");
    assert_eq!(changes.borrow().as_slice(), ["héXb"]);
    assert_eq!(
        field.selected_range(),
        Some(NSRange::new(3, 0)),
        "the caret lands after the inserted text"
    );

    // Undo of the surrogate-pair replacement restores the exact original
    // text through the same change notification.
    let undo = editor
        .undoManager()
        .expect("the field editor carries an undo manager");
    undo.undo();
    crate::harness::pump_main_turn();
    assert_eq!(
        field.string(),
        "hé😀b",
        "undo restores the pre-replacement text"
    );
    assert_eq!(
        changes.borrow().as_slice(),
        ["héXb", "hé😀b"],
        "the editor's DidUndo notification reports the restored text once"
    );
    undo.redo();
    crate::harness::pump_main_turn();
    assert_eq!(field.string(), "héXb", "redo replays the replacement");
    assert_eq!(
        changes.borrow().as_slice(),
        ["héXb", "hé😀b", "héXb"],
        "DidRedo reports the replayed text once"
    );
    undo.undo();
    crate::harness::pump_main_turn();

    // A caret insertion is an empty-range replacement.
    field.replace_range(NSRange::new(0, 0), &NSString::from_str(">"));
    assert_eq!(field.string(), ">hé😀b");

    window.close();
}

/// A single-line field's `replace_range` is the same entry a pasted
/// insertion takes, so embedded newlines never survive into it.
fn a_single_line_fields_replacement_keeps_its_line_invariant() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    let field = TextField::new(mtm, Some(1));
    cocoa_ui::view::set_frame(&field, Rect::new(10.0, 10.0, 200.0, 24.0));
    host.add_subview(&field);

    assert!(field.begin_editing());
    field.replace_range(NSRange::new(0, 0), &NSString::from_str("a\nb\nc"));
    assert!(
        !field.string().contains('\n'),
        "a single-line field admitted a newline: {:?}",
        field.string()
    );
    window.close();
}

/// `set_plain(true)` removes the rounded bezel, border, background fill, and
/// focus ring while keeping editing, change notifications, and focus intact;
/// `set_plain(false)` restores the platform chrome.
fn a_plain_field_drops_chrome_while_keeping_editing_and_focus() {
    use cocoa_ui::objc2_app_kit::NSFocusRingType;

    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    let field = TextField::new(mtm, Some(1));
    cocoa_ui::view::set_frame(&field, Rect::new(10.0, 10.0, 200.0, 24.0));
    host.add_subview(&field);

    assert!(field.isBezeled(), "new fields start with the rounded bezel");
    // A rounded bezel can supply its own fill with drawsBackground off.
    let draws_background = field.drawsBackground();
    let background = field.backgroundColor();

    field.set_plain(true);
    assert!(!field.isBezeled(), "a plain field drops its bezel");
    assert!(!field.isBordered(), "a plain field drops its border");
    assert!(
        !field.drawsBackground(),
        "a plain field drops its background fill"
    );
    assert_eq!(
        field.focusRingType(),
        NSFocusRingType::None,
        "a plain field drops the platform focus ring"
    );
    assert!(field.isEditable(), "a plain field stays editable");
    assert!(field.isSelectable(), "a plain field stays selectable");

    let changes = Rc::new(RefCell::new(Vec::<String>::new()));
    field.on_change({
        let changes = Rc::clone(&changes);
        move |field| changes.borrow_mut().push(field.string())
    });
    assert!(
        field.begin_editing(),
        "a plain field still takes first-responder focus"
    );
    field.replace_range(NSRange::new(0, 0), &NSString::from_str("hello"));
    assert_eq!(field.string(), "hello");
    assert_eq!(changes.borrow().as_slice(), ["hello"]);

    field.set_plain(false);
    assert!(field.isBezeled(), "set_plain(false) restores the bezel");
    assert_eq!(
        field.drawsBackground(),
        draws_background,
        "set_plain(false) restores the original background drawing mode"
    );
    assert_eq!(field.backgroundColor(), background);
    assert_eq!(
        field.focusRingType(),
        NSFocusRingType::Default,
        "set_plain(false) restores the default focus ring"
    );

    window.close();
}

/// `textView:menu:forEvent:atIndex:` is the field editor's context-menu
/// hook and the field is its delegate: a right-click menu request reaches
/// the installed handler with the standard menu, whose items stay and
/// whose appended rows the method returns.
fn the_edit_menu_handler_appends_to_the_field_editors_menu() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    let field = TextField::new(mtm, None);
    cocoa_ui::view::set_frame(&field, Rect::new(10.0, 10.0, 200.0, 24.0));
    host.add_subview(&field);
    assert!(field.begin_editing());
    let editor = field.field_editor().unwrap();

    let asked = Rc::new(Cell::new(0u32));
    field.install_edit_menu_handler({
        let asked = Rc::clone(&asked);
        move |_field, _editor, menu| {
            asked.set(asked.get() + 1);
            menu.addItem(&NSMenuItem::new(mtm));
            if let Some(item) = menu.itemAtIndex(menu.numberOfItems() - 1) {
                item.setTitle(&NSString::from_str("Custom Row"));
            }
        }
    });

    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::RightMouseDown,
        NSPoint::new(5.0, 5.0),
        NSEventModifierFlags::empty(),
        0.0,
        window.native().windowNumber(),
        None,
        1,
        1,
        0.0,
    )
    .expect("a right-mouse-down event constructs");
    let menu = editor
        .menuForEvent(&event)
        .expect("the field editor produced a menu");

    assert!(asked.get() > 0, "the delegate hook never ran");
    assert!(
        menu.itemWithTitle(&NSString::from_str("Custom Row"))
            .is_some(),
        "the appended row is missing from the editor's menu"
    );
    assert!(
        menu.numberOfItems() > 1,
        "the platform's standard rows were replaced rather than kept"
    );
    window.close();
}

/// Two fields share the window's field editor: editing `A`, then moving
/// editing to `B` ends `A`'s session — its undo observers retire and its
/// `on_change` stays silent while `B`'s own undo reports once.
fn a_fields_history_observation_retires_when_editing_moves() {
    let mtm = marker();
    let window = Window::new(mtm, Rect::new(0.0, 0.0, 400.0, 300.0), WindowStyle::TITLED);
    let host = HostView::new(mtm, window.content_rect());
    window.set_content_view(&host);
    let field_a = TextField::new(mtm, None);
    cocoa_ui::view::set_frame(&field_a, Rect::new(10.0, 10.0, 200.0, 24.0));
    host.add_subview(&field_a);
    let field_b = TextField::new(mtm, None);
    cocoa_ui::view::set_frame(&field_b, Rect::new(10.0, 44.0, 200.0, 24.0));
    host.add_subview(&field_b);
    field_a.setStringValue(&NSString::from_str("a"));
    field_b.setStringValue(&NSString::from_str("b"));

    let a_changes = Rc::new(RefCell::new(Vec::<String>::new()));
    field_a.on_change({
        let a_changes = Rc::clone(&a_changes);
        move |field| a_changes.borrow_mut().push(field.string())
    });
    let b_changes = Rc::new(RefCell::new(Vec::<String>::new()));
    field_b.on_change({
        let b_changes = Rc::clone(&b_changes);
        move |field| b_changes.borrow_mut().push(field.string())
    });

    assert!(field_a.begin_editing(), "A never began editing");
    field_a.replace_range(NSRange::new(0, 1), &NSString::from_str("A"));
    assert_eq!(a_changes.borrow().as_slice(), ["A"]);

    // Editing moves to B: the shared editor transfers and A's
    // `controlTextDidEndEditing` retires its session observers.
    assert!(field_b.begin_editing(), "B never began editing");
    field_b.replace_range(NSRange::new(0, 1), &NSString::from_str("B"));
    assert_eq!(b_changes.borrow().as_slice(), ["B"]);

    let undo = field_b
        .field_editor()
        .expect("B has the shared editor")
        .undoManager()
        .expect("the field editor carries an undo manager");
    undo.undo();
    crate::harness::pump_main_turn();
    assert_eq!(
        b_changes.borrow().as_slice(),
        ["B", "b"],
        "B's session reports its undo"
    );
    assert_eq!(
        a_changes.borrow().as_slice(),
        ["A"],
        "A's retired session reports nothing"
    );

    window.close();
}

/// The hit-test stack a span tap reads: each word's rectangles sit where
/// the label lays the word out, a point inside a word maps to it, slack past
/// the text maps nowhere, and a one-line limit elides the tail it truncates.
fn a_labels_hit_test_geometry_follows_its_layout() {
    let mtm = marker();
    let label = Label::label_with_string(mtm, "alpha beta");
    label.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(0.0, 0.0),
        cocoa_ui::objc2_foundation::NSSize::new(320.0, 240.0),
    ));
    let alpha = label.rects(0..5);
    let beta = label.rects(6..10);
    assert_eq!(alpha.len(), 1, "'alpha' lays out on one line: {alpha:?}");
    assert_eq!(beta.len(), 1, "'beta' lays out on one line: {beta:?}");
    let (alpha, beta) = (alpha[0], beta[0]);
    assert!(
        alpha.origin.x + alpha.size.width <= beta.origin.x,
        "'alpha' {alpha:?} must precede 'beta' {beta:?}"
    );
    let center = |rect: cocoa_ui::geometry::Rect| {
        cocoa_ui::Point::new(
            rect.origin.x + rect.size.width / 2.0,
            rect.origin.y + rect.size.height / 2.0,
        )
    };
    assert!(
        label.character_index(center(alpha)).is_some_and(|i| i < 5),
        "the middle of 'alpha' must map inside it, got {:?}",
        label.character_index(center(alpha)),
    );
    assert!(
        label
            .character_index(center(beta))
            .is_some_and(|i| (6..10).contains(&i)),
        "the middle of 'beta' must map inside it, got {:?}",
        label.character_index(center(beta)),
    );
    assert_eq!(
        label.character_index(cocoa_ui::Point::new(300.0, center(alpha).y)),
        None,
        "a point past the text must not map to a character"
    );

    // Narrower than the text on one line: the tail is truncated, and the
    // elided word neither hits nor covers any rectangle.
    label.set_line_limit(1);
    label.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::new(0.0, 0.0),
        cocoa_ui::objc2_foundation::NSSize::new(alpha.size.width + 4.0, 240.0),
    ));
    assert!(
        label.rects(6..10).is_empty(),
        "the truncated 'beta' covers {:?}",
        label.rects(6..10)
    );
    assert_ne!(
        label.rects(0..5),
        Vec::new(),
        "the visible part of 'alpha' still covers a rectangle"
    );
}

fn reactive_parent_update_propagates_to_untagged_sublayers_and_preserves_nested_override() {
    use cocoa_ui::dynamic_range::{self, DynamicRange};
    use cocoa_ui::objc2_quartz_core::{CADynamicRangeHigh, CADynamicRangeStandard, CALayer};

    let mtm = marker();
    let parent = HostView::new(mtm, Rect::new(0.0, 0.0, 120.0, 120.0));
    parent.setWantsLayer(true);
    let untagged_child = HostView::new(mtm, Rect::new(0.0, 0.0, 60.0, 60.0));
    untagged_child.setWantsLayer(true);
    let nested_override = HostView::new(mtm, Rect::new(60.0, 0.0, 60.0, 60.0));
    nested_override.setWantsLayer(true);
    parent.add_subview(&untagged_child);
    parent.add_subview(&nested_override);

    let parent_layer = parent
        .layer()
        .expect("layer-backed parent view has a CALayer");
    let untagged_layer = CALayer::layer();
    untagged_child.setLayer(Some(&untagged_layer));
    untagged_child.setWantsLayer(true);
    parent_layer.addSublayer(&untagged_layer);
    let extra_untagged = CALayer::layer();
    untagged_layer.addSublayer(&extra_untagged);

    let nested_layer = CALayer::layer();
    nested_override.setLayer(Some(&nested_layer));
    nested_override.setWantsLayer(true);
    parent_layer.addSublayer(&nested_layer);
    let nested_sublayer = CALayer::layer();
    nested_layer.addSublayer(&nested_sublayer);

    // Initial mount stamps `Standard` on `parent` and propagates without tagging
    // untagged descendants, while `nested_override` gets its own explicit tag.
    dynamic_range::apply_to_view(DynamicRange::Standard, &parent);
    dynamic_range::apply_to_view(DynamicRange::Standard, &nested_override);

    // Reactive parent update (`Standard -> High`) must reach untagged children
    // and sublayers while leaving the explicitly overridden nested subtree at `Standard`.
    dynamic_range::apply_to_view(DynamicRange::High, &parent);

    // SAFETY: `CADynamicRange*` are immutable Core Animation string constants.
    let (high, standard) = unsafe { (CADynamicRangeHigh, CADynamicRangeStandard) };
    assert_eq!(&*parent_layer.preferredDynamicRange(), high);
    assert_eq!(&*untagged_layer.preferredDynamicRange(), high);
    assert_eq!(&*extra_untagged.preferredDynamicRange(), high);
    assert_eq!(&*nested_layer.preferredDynamicRange(), standard);
    assert_eq!(&*nested_sublayer.preferredDynamicRange(), standard);

    // Subsequent parent toggle (`High -> Standard`) must also update untagged sublayers.
    dynamic_range::apply_to_view(DynamicRange::Standard, &parent);
    assert_eq!(&*parent_layer.preferredDynamicRange(), standard);
    assert_eq!(&*untagged_layer.preferredDynamicRange(), standard);
    assert_eq!(&*extra_untagged.preferredDynamicRange(), standard);

    // Toggling the nested override directly updates only that subtree.
    dynamic_range::apply_to_view(DynamicRange::High, &nested_override);
    assert_eq!(&*nested_layer.preferredDynamicRange(), high);
    assert_eq!(&*nested_sublayer.preferredDynamicRange(), high);
}
