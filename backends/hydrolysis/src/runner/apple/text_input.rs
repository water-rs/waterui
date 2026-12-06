//! The document and embedded-surface stream client Apple's text system edits.
//!
//! `NSTextInputClient` (`AppKit`) and `UITextInput` (`UIKit`) queries and edits
//! arrive between frames and during them — showing the keyboard asks for the
//! document while the frame that raised it still runs — so the editing state is
//! shared apart from the window session. When a Hydrolysis text editor is
//! focused, edits rewrite its range-editing mirror at once and flush into the
//! focused model at the head of the next frame. When an embedded surface (such
//! as a GPU surface or canvas) reports an active IME caret instead, queries and
//! edits delegate to [`StreamTextInputClient`], which forwards text and
//! composition events through the window's normal input queue.

use std::cell::Cell;
#[cfg(any(feature = "text-field", feature = "secure-field"))]
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

#[cfg(any(feature = "text-field", feature = "secure-field"))]
use cocoa_ui::ContentType as KitContentType;
#[cfg(target_os = "macos")]
use cocoa_ui::appkit::input_view::InputView;
use cocoa_ui::geometry::Rect;
use cocoa_ui::input::SurfaceEvent;
#[cfg(any(feature = "text-field", feature = "secure-field"))]
use cocoa_ui::text_input::{
    Autocapitalization, Autocorrection, KeyboardType, ReturnKey, next_grapheme, previous_grapheme,
};
use cocoa_ui::text_input::{
    StreamTextInputClient, TextInputClient, TextInputNotifier, TextInputTraits,
};
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::input_view::InputView;
use kurbo::Point;
#[cfg(any(feature = "text-field", feature = "secure-field"))]
use waterui_controls::input::{
    Capitalization as WaterCapitalization, ContentType as WaterContentType,
    KeyboardType as WaterKeyboardType, SubmitLabel as WaterSubmitLabel,
};

#[cfg(any(feature = "text-field", feature = "secure-field"))]
use crate::renderer::FocusedEditorSnapshot;
use crate::renderer::SemanticCore;
#[cfg(any(feature = "text-field", feature = "secure-field"))]
use crate::runner::editing::{EditingSession, utf16_len, utf16_to_byte};
use crate::text::ParleyEngine;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ActiveTarget {
    #[default]
    None,
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    Editor(u64),
    Embedded(usize),
}

/// The shared text-input state of one window or scene.
pub(super) struct ImeShared {
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    session: RefCell<EditingSession>,
    /// The focused editor as the last frame left it; the geometry queries
    /// resolve against its display layout.
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    snapshot: RefCell<Option<FocusedEditorSnapshot<ParleyEngine>>>,
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    traits: Cell<TextInputTraits>,
    /// The keyboard's return key was pressed; the next frame performs the
    /// editor's action against the focused model.
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    pending_return: Cell<bool>,
    /// An edit rewrote the mirror since the last flush.
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    needs_flush: Cell<bool>,
    /// Stream client serving focused embedded surfaces (GPU views, canvases).
    stream: StreamTextInputClient,
    /// Stable sink identity of the focused embedded surface that exposes an IME caret.
    embedded_target: Cell<Option<usize>>,
    /// Window-space caret rectangle of the focused embedded surface.
    embedded_caret: Rc<Cell<Option<Rect>>>,
    /// Active text-input target identity as of the last sync.
    active_target: Cell<ActiveTarget>,
    notifier: TextInputNotifier,
    /// Schedules the frame that flushes an edit into the focused model.
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    request_frame: Rc<dyn Fn()>,
}

impl ImeShared {
    pub(super) fn new(
        view: &InputView,
        deliver: Rc<dyn Fn(SurfaceEvent)>,
        request_frame: Rc<dyn Fn()>,
    ) -> Rc<Self> {
        let embedded_caret = Rc::new(Cell::new(None));
        let caret = Rc::clone(&embedded_caret);
        let stream = StreamTextInputClient::new(deliver, move || caret.get(), view);
        Self::from_parts(
            view.text_input_notifier(),
            stream,
            embedded_caret,
            request_frame,
        )
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        notifier: TextInputNotifier,
        deliver: Rc<dyn Fn(SurfaceEvent)>,
        request_frame: Rc<dyn Fn()>,
    ) -> Rc<Self> {
        let embedded_caret = Rc::new(Cell::new(None));
        let caret = Rc::clone(&embedded_caret);
        let stream = StreamTextInputClient::new_detached(deliver, move || caret.get());
        Self::from_parts(notifier, stream, embedded_caret, request_frame)
    }

    fn from_parts(
        notifier: TextInputNotifier,
        stream: StreamTextInputClient,
        embedded_caret: Rc<Cell<Option<Rect>>>,
        request_frame: Rc<dyn Fn()>,
    ) -> Rc<Self> {
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        let _ = request_frame;
        Rc::new(Self {
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            session: RefCell::new(EditingSession::new()),
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            snapshot: RefCell::new(None),
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            traits: Cell::new(TextInputTraits::default()),
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            pending_return: Cell::new(false),
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            needs_flush: Cell::new(false),
            stream,
            embedded_target: Cell::new(None),
            embedded_caret,
            active_target: Cell::new(ActiveTarget::None),
            notifier,
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            request_frame,
        })
    }

    /// Writes the mirror's pending edits into the focused model. Runs at the
    /// head of a frame, before input is dispatched, so the frame lays out the
    /// edited document.
    pub(super) fn flush(&self, core: &mut SemanticCore<ParleyEngine>) {
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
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
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        let _ = core;
    }

    /// Splices the renderer's authoritative editor and embedded-surface IME
    /// state into the client after a frame and tells the input method what
    /// moved beneath it.
    pub(super) fn sync_from_renderer(&self, renderer: &SemanticCore<ParleyEngine>) {
        let embedded = renderer.focused_embedded_ime_target();
        let next_embedded_target = embedded.map(|(id, _)| id);
        let next_embedded_caret = embedded.map(|(_, bounds)| rect(bounds));
        let prev_embedded_caret = self.embedded_caret.replace(next_embedded_caret);
        self.embedded_target.set(next_embedded_target);

        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        let (editor_target, text_changed, selection_changed) = {
            let snapshot = renderer.focused_editor_snapshot();
            let (focused, editor_id, text_changed, selection_changed) = {
                let mut session = self.session.borrow_mut();
                let before_text = session.text().to_owned();
                let before_selection = session.selection();
                let before_composing = session.composing();
                session.sync_from_renderer(snapshot.as_ref());
                session.clear_dirty();
                (
                    session.focused(),
                    session.editor_id(),
                    session.text() != before_text || session.composing() != before_composing,
                    session.selection() != before_selection,
                )
            };
            if let Some(snapshot) = &snapshot {
                self.traits.set(traits_of(snapshot));
            }
            self.snapshot.replace(snapshot);
            (
                focused.then_some(editor_id),
                text_changed,
                selection_changed,
            )
        };

        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        let next_target = editor_target.map_or_else(
            || next_embedded_target.map_or(ActiveTarget::None, ActiveTarget::Embedded),
            ActiveTarget::Editor,
        );

        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        let next_target = next_embedded_target.map_or(ActiveTarget::None, ActiveTarget::Embedded);

        let target_changed = self.active_target.replace(next_target) != next_target;
        if target_changed {
            self.stream.clear_marked();
            self.notifier.reset();
            return;
        }

        match next_target {
            ActiveTarget::None => {}
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            ActiveTarget::Editor(_) => {
                if text_changed {
                    self.notifier.will_change_text();
                    self.notifier.did_change_text();
                }
                if selection_changed {
                    self.notifier.will_change_selection();
                    self.notifier.did_change_selection();
                }
            }
            ActiveTarget::Embedded(_) => {
                if next_embedded_caret != prev_embedded_caret {
                    self.notifier.will_change_selection();
                    self.notifier.did_change_selection();
                }
            }
        }
    }

    fn is_document_editing(&self) -> bool {
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.session.borrow().focused()
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            false
        }
    }

    fn is_embedded_editing(&self) -> bool {
        !self.is_document_editing()
            && (self.embedded_target.get().is_some() || self.stream.marked_range().is_some())
    }

    /// Runs one edit against the mirror for the editor that owns the
    /// document now, then schedules the frame that flushes it.
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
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
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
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
#[cfg(any(feature = "text-field", feature = "secure-field"))]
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
        self.0.is_document_editing() || self.0.is_embedded_editing()
    }

    fn owns_document(&self) -> bool {
        !self.0.is_embedded_editing()
    }

    fn traits(&self) -> TextInputTraits {
        if self.0.is_embedded_editing() {
            return self.0.stream.traits();
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.traits.get()
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.traits()
        }
    }

    fn len(&self) -> usize {
        if self.0.is_embedded_editing() {
            return self.0.stream.len();
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            utf16_len(self.0.session.borrow().text())
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.len()
        }
    }

    fn text(&self, range: Range<usize>) -> String {
        if self.0.is_embedded_editing() {
            return self.0.stream.text(range);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            let session = self.0.session.borrow();
            let text = session.text();
            text[utf16_to_byte(text, range.start)..utf16_to_byte(text, range.end)].to_owned()
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.text(range)
        }
    }

    fn selection(&self) -> Range<usize> {
        if self.0.is_embedded_editing() {
            return self.0.stream.selection();
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            let (start, end) = self.0.session.borrow().selection();
            start.min(end)..start.max(end)
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.selection()
        }
    }

    fn set_selection(&self, range: Range<usize>) {
        if self.0.is_embedded_editing() {
            self.0.stream.set_selection(range);
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.ops(|session, editor| {
                session.set_selection(editor, to_i32(range.start), to_i32(range.end));
            });
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.set_selection(range);
        }
    }

    fn marked_range(&self) -> Option<Range<usize>> {
        if self.0.is_embedded_editing() {
            return self.0.stream.marked_range();
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.session.borrow().composing()
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.marked_range()
        }
    }

    fn set_marked_text(&self, text: &str, selected: Range<usize>) {
        if self.0.is_embedded_editing() {
            self.0.stream.set_marked_text(text, selected);
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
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
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.set_marked_text(text, selected);
        }
    }

    fn unmark_text(&self) {
        if self.0.is_embedded_editing() {
            self.0.stream.unmark_text();
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.ops(EditingSession::finish_composing_text);
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.unmark_text();
        }
    }

    fn replace(&self, range: Range<usize>, text: &str) {
        if self.0.is_embedded_editing() {
            self.0.stream.replace(range, text);
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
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
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.replace(range, text);
        }
    }

    fn first_rect(&self, range: Range<usize>) -> Rect {
        if self.0.is_embedded_editing() {
            return self.0.stream.first_rect(range);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.geometry(|session, snapshot| {
                let mut first = None;
                session.range_rects(snapshot, range.start, range.end, |rect| {
                    first.get_or_insert(rect);
                });
                rect(first.unwrap_or_else(|| session.caret_rect_at(snapshot, range.start)))
            })
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.first_rect(range)
        }
    }

    fn caret_rect(&self, offset: usize) -> Rect {
        if self.0.is_embedded_editing() {
            return self.0.stream.caret_rect(offset);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0
                .geometry(|session, snapshot| rect(session.caret_rect_at(snapshot, offset)))
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.caret_rect(offset)
        }
    }

    fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        if self.0.is_embedded_editing() {
            return self.0.stream.selection_rects(range);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.geometry(|session, snapshot| {
                let mut rects = Vec::new();
                session.range_rects(snapshot, range.start, range.end, |each| {
                    rects.push(rect(each));
                });
                rects
            })
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.selection_rects(range)
        }
    }

    fn closest_offset(&self, point: Point) -> usize {
        if self.0.is_embedded_editing() {
            return self.0.stream.closest_offset(point);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0
                .geometry(|session, snapshot| session.offset_at_point(snapshot, point.x, point.y))
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.closest_offset(point)
        }
    }

    fn perform_return(&self) {
        if self.0.is_embedded_editing() {
            self.0.stream.perform_return();
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            self.0.pending_return.set(true);
            (self.0.request_frame)();
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.perform_return();
        }
    }

    fn delete_backward(&self) {
        if self.0.is_embedded_editing() {
            self.0.stream.delete_backward();
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            let selection = self.selection();
            let range = if selection.is_empty() {
                if selection.start == 0 {
                    return;
                }
                previous_grapheme(self, selection.start)
            } else {
                selection
            };
            self.replace(range, "");
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.delete_backward();
        }
    }

    fn delete_forward(&self) {
        if self.0.is_embedded_editing() {
            self.0.stream.delete_forward();
            return;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            let selection = self.selection();
            let range = if selection.is_empty() {
                if selection.end >= self.len() {
                    return;
                }
                next_grapheme(self, selection.end)
            } else {
                selection
            };
            self.replace(range, "");
        }
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        {
            self.0.stream.delete_forward();
        }
    }
}

/// An offset within an `i32` the editing protocol takes; a document that
/// long is not a text field.
#[cfg(any(feature = "text-field", feature = "secure-field"))]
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
            let ime = ImeShared::new_for_test(
                TextInputNotifier::default(),
                Rc::new(|_| {}),
                Rc::new(move || wake.set(wake.get() + 1)),
            );
            ime.sync_from_renderer(runtime.renderer());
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
            self.ime.sync_from_renderer(self.runtime.renderer());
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

#[cfg(all(test, hydrolysis_canvas))]
mod embedded_tests {
    use core::time::Duration;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Instant;

    use cocoa_ui::input::{Code, Key, Modifiers, NamedKey, SurfaceEvent};
    use cocoa_ui::text_input::{TextInputClient as _, TextInputNotifier};
    use waterui::ViewExt as _;
    use waterui::canvas::Canvas;
    use waterui_core::handler::AnyViewBuilder;
    use waterui_core::layout::{Point, Rect, Size};
    use waterui_core::{AnyView, Str};
    use waterui_graphics::input::SurfaceInputEvent;

    use super::{DocumentClient, ImeShared};
    use crate::HeadlessRuntime;
    use crate::platform::{InputEvent, PointerButton, PointerKind};
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use crate::runner::apple::input::InputTranslator;

    const POINTER_ID: u64 = 17;

    struct EmbeddedHarness {
        runtime: HeadlessRuntime,
        ime: Rc<ImeShared>,
        client: DocumentClient,
        translator: Rc<RefCell<InputTranslator>>,
        queued: Rc<RefCell<Vec<InputEvent>>>,
        surface_events: Rc<RefCell<Vec<SurfaceInputEvent>>>,
        clock: Instant,
    }

    impl EmbeddedHarness {
        fn focused_canvas() -> Self {
            let surface_events = Rc::new(RefCell::new(Vec::<SurfaceInputEvent>::new()));
            let recorded = Rc::clone(&surface_events);
            let canvas = Canvas::new(|_cx| {})
                .on_input(move |event| recorded.borrow_mut().push(event.clone()))
                .on_ime_caret(|| Some(Rect::new(Point::new(12.0, 24.0), Size::new(2.0, 16.0))))
                .width(300.0)
                .height(200.0);
            let view = RefCell::new(Some(AnyView::new(canvas)));
            let builder = AnyViewBuilder::<AnyView>::new(move || {
                view.borrow_mut().take().expect("test view builds once")
            });
            let mut runtime = HeadlessRuntime::new_for_tests(
                test_environment(),
                builder,
                400,
                300,
                MinimalTestTheme::default(),
            );
            let mut clock = Instant::now();
            for _ in 0..4 {
                clock += Duration::from_millis(16);
                let _ = runtime.pump_at(false, clock);
            }
            let (x, y) = (200.0_f32, 150.0_f32);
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
            for _ in 0..4 {
                clock += Duration::from_millis(16);
                let _ = runtime.pump_at(false, clock);
            }
            assert!(
                runtime.renderer().focused_embedded_ime_target().is_some(),
                "clicking the canvas must focus the embedded IME target"
            );
            surface_events.borrow_mut().clear();

            let translator = Rc::new(RefCell::new(InputTranslator::default()));
            let queued = Rc::new(RefCell::new(Vec::<InputEvent>::new()));
            let deliver = {
                let translator = Rc::clone(&translator);
                let queued = Rc::clone(&queued);
                Rc::new(move |event| {
                    if let Some(input) = translator.borrow_mut().translate(event) {
                        queued.borrow_mut().push(input);
                    }
                })
            };
            let ime =
                ImeShared::new_for_test(TextInputNotifier::default(), deliver, Rc::new(|| {}));
            ime.sync_from_renderer(runtime.renderer());
            let client = DocumentClient(Rc::clone(&ime));
            assert!(client.is_editing());
            assert!(!client.owns_document());
            Self {
                runtime,
                ime,
                client,
                translator,
                queued,
                surface_events,
                clock,
            }
        }

        fn push_surface(&self, event: SurfaceEvent) {
            if let Some(input) = self.translator.borrow_mut().translate(event) {
                self.queued.borrow_mut().push(input);
            }
        }

        fn pump(&mut self) {
            for event in self.queued.borrow_mut().drain(..) {
                self.runtime.push_input_event(event);
            }
            self.ime.flush(self.runtime.renderer_mut());
            self.clock += Duration::from_millis(16);
            let _ = self.runtime.pump_at(false, self.clock);
            self.ime.sync_from_renderer(self.runtime.renderer());
        }
    }

    #[test]
    fn embedded_surface_receives_key_before_text_and_suppresses_consumed_chord_text() {
        let mut harness = EmbeddedHarness::focused_canvas();
        harness.push_surface(SurfaceEvent::Key {
            pressed: true,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: Modifiers::empty(),
            repeat: false,
        });
        harness.client.replace(0..0, "a");
        harness.push_surface(SurfaceEvent::Key {
            pressed: false,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: Modifiers::empty(),
            repeat: false,
        });
        harness.pump();

        let events = harness.surface_events.take();
        assert_eq!(events.len(), 3, "expected press, text, release: {events:?}");
        assert!(matches!(
            &events[0],
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character(ch),
                code: Code::KeyA,
                ..
            } if ch == "a"
        ));
        assert_eq!(events[1], SurfaceInputEvent::TextInput(Str::from("a")));
        assert!(matches!(
            &events[2],
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Character(ch),
                code: Code::KeyA,
                ..
            } if ch == "a"
        ));

        // Soft-keyboard Return & Backspace on an unmarked stream client emit Enter/Backspace key pairs.
        harness.client.perform_return();
        harness.client.delete_backward();
        harness.pump();
        let soft_keys = harness.surface_events.take();
        assert_eq!(
            soft_keys.len(),
            4,
            "expected Enter press/release and Backspace press/release: {soft_keys:?}"
        );
        assert!(matches!(
            &soft_keys[0],
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Enter),
                code: Code::Enter,
                ..
            }
        ));
        assert!(matches!(
            &soft_keys[1],
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Enter),
                code: Code::Enter,
                ..
            }
        ));
        assert!(matches!(
            &soft_keys[2],
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Backspace),
                code: Code::Backspace,
                ..
            }
        ));
        assert!(matches!(
            &soft_keys[3],
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Backspace),
                code: Code::Backspace,
                ..
            }
        ));

        // Ctrl+Tab is declined by embedded key routing and consumed by focus traversal,
        // so any paired `KeyText` in the same batch is suppressed.
        harness.push_surface(SurfaceEvent::Key {
            pressed: true,
            key: Key::Named(NamedKey::Tab),
            code: Code::Tab,
            modifiers: Modifiers::CONTROL,
            repeat: false,
        });
        harness.client.replace(0..0, "\t");
        harness.pump();
        let after_chord = harness.surface_events.take();
        assert!(
            !after_chord
                .iter()
                .any(|event| matches!(event, SurfaceInputEvent::TextInput(_))),
            "a consumed traversal chord must suppress paired KeyText: {after_chord:?}"
        );
    }

    #[test]
    fn embedded_surface_receives_cjk_compositions_through_stream_client() {
        let mut harness = EmbeddedHarness::focused_canvas();
        for (preedit, committed) in [
            ("n i h a o", "你好"),
            ("にほんご", "日本語"),
            ("ㅎㅏㄴ", "한글"),
        ] {
            let len = preedit.encode_utf16().count();
            harness.client.set_marked_text(preedit, len..len);
            harness.pump();
            harness.client.replace(0..len, committed);
            harness.pump();

            let events = harness.surface_events.take();
            assert_eq!(
                events,
                vec![
                    SurfaceInputEvent::CompositionStart,
                    SurfaceInputEvent::CompositionUpdate {
                        text: Str::from(preedit),
                        caret: Some(preedit.len()),
                    },
                    SurfaceInputEvent::CompositionCommit(Str::from(committed)),
                ],
                "CJK composition '{committed}' must flow through StreamTextInputClient + InputTranslator"
            );
        }
    }
}
