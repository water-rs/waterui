//! The document `UIKit`'s text system edits: the focused editor's range
//! editing mirror, as a `cocoa_ui` [`TextInputClient`].
//!
//! `UITextInput` queries and edits arrive between frames and during them —
//! showing the keyboard asks for the document while the frame that raised it
//! still runs — so the document is shared state apart from the window
//! session. An edit rewrites the mirror at once, where the very next query
//! reads it back, and the next frame writes the mirror's projection into the
//! focused model (`flush`) before it dispatches input. After each frame the
//! renderer's authoritative snapshot is spliced back in; whatever it changed
//! beyond what `UIKit` itself did is announced to the input method, so its
//! context never drifts from the document.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use cocoa_ui::ContentType as KitContentType;
use cocoa_ui::geometry::Rect;
use cocoa_ui::text_input::{
    Autocapitalization, Autocorrection, KeyboardType, ReturnKey, TextInputClient,
    TextInputNotifier, TextInputTraits,
};
use kurbo::Point;
use waterui_controls::input::{
    Capitalization as WaterCapitalization, ContentType as WaterContentType,
    KeyboardType as WaterKeyboardType, SubmitLabel as WaterSubmitLabel,
};

use crate::renderer::{FocusedEditorSnapshot, SemanticCore};
use crate::runner::editing::{EditingSession, utf16_len, utf16_to_byte};
use crate::text::ParleyEngine;

/// The shared document state of one scene.
pub(super) struct ImeShared {
    session: RefCell<EditingSession>,
    /// The focused editor as the last frame left it; the geometry queries
    /// resolve against its display layout.
    snapshot: RefCell<Option<FocusedEditorSnapshot<ParleyEngine>>>,
    traits: Cell<TextInputTraits>,
    /// The keyboard's return key was pressed; the next frame performs the
    /// editor's action against the focused model.
    pending_return: Cell<bool>,
    /// An edit rewrote the mirror since the last flush.
    needs_flush: Cell<bool>,
    notifier: TextInputNotifier,
    /// Schedules the frame that flushes an edit into the focused model.
    request_frame: Rc<dyn Fn()>,
}

impl ImeShared {
    pub(super) fn new(notifier: TextInputNotifier, request_frame: Rc<dyn Fn()>) -> Rc<Self> {
        Rc::new(Self {
            session: RefCell::new(EditingSession::new()),
            snapshot: RefCell::new(None),
            traits: Cell::new(TextInputTraits::default()),
            pending_return: Cell::new(false),
            needs_flush: Cell::new(false),
            notifier,
            request_frame,
        })
    }

    /// Writes the mirror's pending edits into the focused model. Runs at the
    /// head of a frame, before input is dispatched, so the frame lays out the
    /// edited document.
    pub(super) fn flush(&self, core: &mut SemanticCore<ParleyEngine>) {
        let mut session = self.session.borrow_mut();
        if self.pending_return.take() {
            let editor = session.editor_id();
            session.perform_editor_action(editor, 0, core);
            self.needs_flush.set(true);
        }
        if self.needs_flush.take() {
            session.flush(core);
        }
    }

    /// Splices the renderer's authoritative snapshot into the mirror after a
    /// frame and tells the input method what moved beneath it.
    pub(super) fn sync_from_renderer(&self, snapshot: Option<FocusedEditorSnapshot<ParleyEngine>>) {
        let (editor_changed, text_changed, selection_changed) = {
            let mut session = self.session.borrow_mut();
            let before_id = session.editor_id();
            let before_text = session.text().to_owned();
            let before_selection = session.selection();
            let before_composing = session.composing();
            session.sync_from_renderer(snapshot.as_ref());
            session.clear_dirty();
            (
                session.editor_id() != before_id,
                session.text() != before_text || session.composing() != before_composing,
                session.selection() != before_selection,
            )
        };
        if let Some(snapshot) = &snapshot {
            self.traits.set(traits_of(snapshot));
        }
        self.snapshot.replace(snapshot);
        if editor_changed {
            self.notifier.reset();
            return;
        }
        if text_changed {
            self.notifier.will_change_text();
            self.notifier.did_change_text();
        }
        if selection_changed {
            self.notifier.will_change_selection();
            self.notifier.did_change_selection();
        }
    }

    /// Runs one edit against the mirror for the editor that owns the
    /// document now, then schedules the frame that flushes it.
    fn ops<R>(&self, edit: impl FnOnce(&mut EditingSession, u64) -> R) -> R {
        let mut session = self.session.borrow_mut();
        let editor = session.editor_id();
        let result = edit(&mut session, editor);
        drop(session);
        self.needs_flush.set(true);
        (self.request_frame)();
        result
    }

    /// Runs `read` against the focused editor's snapshot and the mirror.
    ///
    /// # Panics
    /// When no editor is focused: `UIKit` only asks for geometry of a
    /// document the client reported editable.
    fn geometry<R>(
        &self,
        read: impl FnOnce(&EditingSession, &FocusedEditorSnapshot<ParleyEngine>) -> R,
    ) -> R {
        let session = self.session.borrow();
        let snapshot = self.snapshot.borrow();
        let snapshot = snapshot
            .as_ref()
            .expect("UIKit asked an unfocused document for geometry");
        read(&session, snapshot)
    }
}

/// The keyboard a focused editor asks for.
const fn traits_of(snapshot: &FocusedEditorSnapshot<ParleyEngine>) -> TextInputTraits {
    let input = snapshot.input;
    let keyboard_type = match input.keyboard {
        WaterKeyboardType::Email => KeyboardType::EmailAddress,
        WaterKeyboardType::URL => KeyboardType::Url,
        WaterKeyboardType::Number => KeyboardType::NumberPad,
        WaterKeyboardType::Decimal => KeyboardType::DecimalPad,
        WaterKeyboardType::PhoneNumber => KeyboardType::PhonePad,
        _ => KeyboardType::Default,
    };
    let return_key = match input.submit_label {
        WaterSubmitLabel::Return => {
            if snapshot.has_submit {
                ReturnKey::Done
            } else {
                ReturnKey::Default
            }
        }
        WaterSubmitLabel::Done => ReturnKey::Done,
        WaterSubmitLabel::Go => ReturnKey::Go,
        WaterSubmitLabel::Next => ReturnKey::Next,
        WaterSubmitLabel::Search => ReturnKey::Search,
        WaterSubmitLabel::Send => ReturnKey::Send,
        WaterSubmitLabel::Join => ReturnKey::Join,
        WaterSubmitLabel::Continue => ReturnKey::Continue,
        _ => ReturnKey::Default,
    };
    let autocorrection = if snapshot.password || !input.autocorrect {
        Autocorrection::Disabled
    } else {
        Autocorrection::Enabled
    };
    let autocapitalization = if snapshot.password {
        Autocapitalization::None
    } else {
        match input.autocapitalization {
            WaterCapitalization::None => Autocapitalization::None,
            WaterCapitalization::Words => Autocapitalization::Words,
            WaterCapitalization::Characters => Autocapitalization::AllCharacters,
            _ => Autocapitalization::Sentences,
        }
    };
    let content_type = if let Some(kind) = input.content_type {
        Some(match kind {
            WaterContentType::Username => KitContentType::Username,
            WaterContentType::Password => KitContentType::Password,
            WaterContentType::NewPassword => KitContentType::NewPassword,
            WaterContentType::EmailAddress => KitContentType::EmailAddress,
            WaterContentType::PhoneNumber => KitContentType::PhoneNumber,
            WaterContentType::OneTimeCode => KitContentType::OneTimeCode,
            WaterContentType::PersonName => KitContentType::PersonName,
            WaterContentType::PostalAddress => KitContentType::PostalAddress,
            WaterContentType::PostalCode => KitContentType::PostalCode,
            WaterContentType::CreditCardNumber => KitContentType::CreditCardNumber,
        })
    } else {
        None
    };
    TextInputTraits {
        keyboard_type,
        return_key,
        secure: snapshot.password,
        autocorrection,
        autocapitalization,
        content_type,
    }
}

/// The `UITextInput` document over [`ImeShared`].
pub(super) struct DocumentClient(pub(super) Rc<ImeShared>);

/// A `cocoa_ui` rectangle from a window-logical one.
const fn rect(rect: kurbo::Rect) -> Rect {
    Rect::new(rect.x0, rect.y0, rect.width(), rect.height())
}

impl TextInputClient for DocumentClient {
    fn is_editing(&self) -> bool {
        self.0.session.borrow().focused()
    }

    fn traits(&self) -> TextInputTraits {
        self.0.traits.get()
    }

    fn len(&self) -> usize {
        utf16_len(self.0.session.borrow().text())
    }

    fn text(&self, range: Range<usize>) -> String {
        let session = self.0.session.borrow();
        let text = session.text();
        text[utf16_to_byte(text, range.start)..utf16_to_byte(text, range.end)].to_owned()
    }

    fn selection(&self) -> Range<usize> {
        let (start, end) = self.0.session.borrow().selection();
        start.min(end)..start.max(end)
    }

    fn set_selection(&self, range: Range<usize>) {
        self.0.ops(|session, editor| {
            session.set_selection(editor, to_i32(range.start), to_i32(range.end));
        });
    }

    fn marked_range(&self) -> Option<Range<usize>> {
        self.0.session.borrow().composing()
    }

    fn set_marked_text(&self, text: &str, selected: Range<usize>) {
        self.0.ops(|session, editor| {
            // The caret rule is unused: the selection is placed explicitly
            // inside the marked text below.
            session.set_composing_text(editor, text, 1);
            let start = session.composing().map_or_else(
                || session.selection().0.saturating_sub(utf16_len(text)),
                |marked| marked.start,
            );
            session.set_selection(
                editor,
                to_i32(start + selected.start),
                to_i32(start + selected.end),
            );
        });
    }

    fn unmark_text(&self) {
        self.0.ops(EditingSession::finish_composing_text);
    }

    fn replace(&self, range: Range<usize>, text: &str) {
        self.0.ops(|session, editor| {
            let (start, end) = (range.start.min(range.end), range.start.max(range.end));
            let marked = session.composing();
            session.replace_range(editor, start, end, text);
            let caret = start + utf16_len(text);
            session.set_selection(editor, to_i32(caret), to_i32(caret));
            // A replacement that touches the marked text commits it.
            if marked.is_some_and(|marked| start <= marked.end && end >= marked.start) {
                session.finish_composing_text(editor);
            }
        });
    }

    fn first_rect(&self, range: Range<usize>) -> Rect {
        self.0.geometry(|session, snapshot| {
            let mut first = None;
            session.range_rects(snapshot, range.start, range.end, |rect| {
                first.get_or_insert(rect);
            });
            rect(first.unwrap_or_else(|| session.caret_rect_at(snapshot, range.start)))
        })
    }

    fn caret_rect(&self, offset: usize) -> Rect {
        self.0
            .geometry(|session, snapshot| rect(session.caret_rect_at(snapshot, offset)))
    }

    fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        self.0.geometry(|session, snapshot| {
            let mut rects = Vec::new();
            session.range_rects(snapshot, range.start, range.end, |each| {
                rects.push(rect(each));
            });
            rects
        })
    }

    fn closest_offset(&self, point: Point) -> usize {
        self.0
            .geometry(|session, snapshot| session.offset_at_point(snapshot, point.x, point.y))
    }

    fn perform_return(&self) {
        self.0.pending_return.set(true);
        (self.0.request_frame)();
    }
}

/// An offset within an `i32` the editing protocol takes; a document that
/// long is not a text field.
fn to_i32(offset: usize) -> i32 {
    i32::try_from(offset).expect("a text field's offsets fit the editing protocol's i32")
}

#[cfg(all(test, feature = "text-field"))]
mod tests {
    use core::time::Duration;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Instant;

    use cocoa_ui::text_input::{TextInputClient as _, TextInputNotifier};
    use nami::Signal as _;
    use waterui::ViewExt as _;
    use waterui_controls::text_field::field;
    use waterui_core::handler::AnyViewBuilder;
    use waterui_core::{AnyView, Binding, Str};

    use super::{DocumentClient, ImeShared};
    use crate::HeadlessRuntime;
    use crate::platform::{InputEvent, PointerButton, PointerKind};
    use crate::renderer::tests::{MinimalTestTheme, test_environment};

    const POINTER_ID: u64 = 11;

    struct Harness {
        runtime: HeadlessRuntime,
        value: Binding<Str>,
        ime: Rc<ImeShared>,
        client: DocumentClient,
        frames_requested: Rc<Cell<usize>>,
        clock: Instant,
    }

    impl Harness {
        fn focused_field(initial: &str) -> Self {
            let value = Binding::container(Str::from(initial.to_owned()));
            let view = RefCell::new(Some(AnyView::new(
                field("Name", &value).width(300.0).height(60.0),
            )));
            let builder = AnyViewBuilder::<AnyView>::new(move || {
                view.borrow_mut().take().expect("test view builds once")
            });
            let mut runtime = HeadlessRuntime::new_for_tests(
                test_environment(),
                builder,
                400,
                640,
                MinimalTestTheme::default(),
            );
            let mut clock = Instant::now();
            for _ in 0..6 {
                clock += Duration::from_millis(16);
                let _ = runtime.pump_at(false, clock);
            }
            let center = runtime.renderer().text_editing.text_input_targets[0]
                .bounds
                .center();
            let x = crate::num_cast::f64_as_f32(center.x);
            let y = crate::num_cast::f64_as_f32(center.y);
            runtime.push_input_event(InputEvent::PointerDown {
                id: POINTER_ID,
                kind: PointerKind::Mouse,
                x,
                y,
                button: PointerButton::Primary,
            });
            runtime.push_input_event(InputEvent::PointerUp {
                id: POINTER_ID,
                kind: PointerKind::Mouse,
                x,
                y,
                button: PointerButton::Primary,
            });
            for _ in 0..6 {
                clock += Duration::from_millis(16);
                let _ = runtime.pump_at(false, clock);
            }
            assert!(
                runtime.focused_text_input_state().is_some(),
                "pressing the field must focus it"
            );
            let frames_requested = Rc::new(Cell::new(0usize));
            let wake = Rc::clone(&frames_requested);
            let ime = ImeShared::new(
                TextInputNotifier::default(),
                Rc::new(move || wake.set(wake.get() + 1)),
            );
            ime.sync_from_renderer(runtime.renderer().focused_editor_snapshot());
            let client = DocumentClient(Rc::clone(&ime));
            Self {
                runtime,
                value,
                ime,
                client,
                frames_requested,
                clock,
            }
        }

        fn flush_and_sync(&mut self) {
            self.ime.flush(self.runtime.renderer_mut());
            self.clock += Duration::from_millis(16);
            let _ = self.runtime.pump_at(false, self.clock);
            self.ime
                .sync_from_renderer(self.runtime.renderer().focused_editor_snapshot());
        }

        fn insert_text(&self, text: &str) {
            let target = self
                .client
                .marked_range()
                .unwrap_or_else(|| self.client.selection());
            self.client.replace(target, text);
        }
    }

    #[test]
    fn macos_direct_commit_replays_through_document_client() {
        let mut harness = Harness::focused_field("");
        harness.insert_text("h");
        harness.flush_and_sync();
        harness.insert_text("i");
        harness.flush_and_sync();
        assert_eq!(harness.value.snapshot().as_str(), "hi");
        assert_eq!(harness.client.selection(), 2..2);
        assert_eq!(harness.client.marked_range(), None);
        assert!(harness.frames_requested.get() >= 2);
    }

    #[test]
    fn macos_cjk_composition_replays_through_document_client() {
        // Replays macos-pinyin plus Japanese and Korean compositions through
        // `TextInputClient` (`set_marked_text` -> candidate update -> commit).
        for (preedit_a, preedit_b, committed, expected_utf16_len) in [
            ("n i h a o", "你好", "你好", 2),
            ("にほんご", "日本語", "日本語", 3),
            ("ㅎㅏㄴ", "한글", "한글", 2),
        ] {
            let mut harness = Harness::focused_field("");
            let len_a = preedit_a.encode_utf16().count();
            harness.client.set_marked_text(preedit_a, len_a..len_a);
            harness.flush_and_sync();
            assert_eq!(harness.client.marked_range(), Some(0..len_a));

            harness.client.set_marked_text(preedit_b, 0..0);
            harness.flush_and_sync();
            assert_eq!(
                harness.client.marked_range(),
                Some(0..preedit_b.encode_utf16().count())
            );

            harness.insert_text(committed);
            harness.flush_and_sync();
            assert_eq!(harness.value.snapshot().as_str(), committed);
            assert_eq!(
                harness.client.selection(),
                expected_utf16_len..expected_utf16_len
            );
            assert_eq!(harness.client.marked_range(), None);
        }
    }

    #[test]
    fn macos_emoji_and_dead_key_replay_through_document_client() {
        // macos-emoji: Character Viewer commits a non-BMP surrogate pair.
        let mut emoji = Harness::focused_field("");
        emoji.insert_text("🙂");
        emoji.flush_and_sync();
        assert_eq!(emoji.value.snapshot().as_str(), "🙂");
        assert_eq!(emoji.client.selection(), 2..2);
        assert_eq!(emoji.client.marked_range(), None);

        // macos-deadkey: Option-e marks "´", then 'e' resolves to "é".
        let mut dead = Harness::focused_field("");
        dead.client.set_marked_text("´", 1..1);
        dead.flush_and_sync();
        assert_eq!(dead.client.marked_range(), Some(0..1));
        dead.insert_text("é");
        dead.flush_and_sync();
        assert_eq!(dead.value.snapshot().as_str(), "é");
        assert_eq!(dead.client.selection(), 1..1);
        assert_eq!(dead.client.marked_range(), None);
    }
}
