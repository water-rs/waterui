//! The document an [`InputView`] edits.
//!
//! `NSTextInputClient` on `AppKit` and `UITextInput` on `UIKit` are both
//! protocols over a *document*: the text, a selection, an optional marked
//! (pre-edit) range, and the geometry of all three. The content behind an
//! [`InputView`] — a self-drawn text editor — owns that document; it
//! implements [`TextInputClient`] and the view answers every protocol query
//! and applies every edit against it. All offsets and ranges are UTF-16 code
//! units, `NSString`'s domain, so a range the platform hands back is a range
//! of the client's document with no conversion.
//!
//! Edits the platform makes (`insertText:…`, `deleteBackward`,
//! `setMarkedText:…`, `doCommandBySelector:`) reach the client through its
//! methods and need no notification. Changes the *content* makes on its own —
//! a remote edit, a programmatic selection, a different field gaining focus —
//! are announced through the [`TextInputNotifier`], so the input method's
//! context never drifts from the document.

use std::cell::RefCell;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

use objc2::rc::Weak;
#[cfg(target_os = "ios")]
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
#[cfg(target_os = "ios")]
use objc2_ui_kit::{
    UIReturnKeyType, UITextAutocapitalizationType, UITextAutocorrectionType, UITextInput,
    UITextInputDelegate,
};

use crate::ContentType;
#[cfg(target_os = "macos")]
use crate::appkit::input_view::InputView;
use crate::geometry::Rect;
use crate::input::{Code, Key, Modifiers, NamedKey, SurfaceEvent};
#[cfg(target_os = "ios")]
use crate::uikit::input_view::InputView;

/// The keyboard layout a field asks for (`UIKeyboardType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyboardType {
    /// The system default keyboard.
    #[default]
    Default,
    /// A keyboard limited to ASCII characters.
    Ascii,
    /// Numbers and punctuation.
    NumbersAndPunctuation,
    /// A keyboard tuned for entering URLs.
    Url,
    /// A numeric keypad.
    NumberPad,
    /// A telephone keypad.
    PhonePad,
    /// A keypad for names and phone numbers.
    NamePhonePad,
    /// A keyboard tuned for email addresses.
    EmailAddress,
    /// A numeric keypad with a decimal separator.
    DecimalPad,
    /// A keyboard tuned for social-media text.
    Twitter,
    /// A keyboard tuned for web searches.
    WebSearch,
    /// An ASCII-only numeric keypad.
    AsciiNumberPad,
}

/// The label and action of the keyboard's return key (`UIReturnKeyType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReturnKey {
    /// The default return key.
    #[default]
    Default,
    /// "Go".
    Go,
    /// "Google".
    Google,
    /// "Join".
    Join,
    /// "Next".
    Next,
    /// "Route".
    Route,
    /// "Search".
    Search,
    /// "Send".
    Send,
    /// "Yahoo".
    Yahoo,
    /// "Done".
    Done,
    /// "Emergency call".
    EmergencyCall,
    /// "Continue".
    Continue,
}

#[cfg(target_os = "ios")]
impl ReturnKey {
    /// The `UIReturnKeyType` this key maps onto.
    #[must_use]
    pub(crate) const fn native(self) -> UIReturnKeyType {
        match self {
            Self::Default => UIReturnKeyType::Default,
            Self::Go => UIReturnKeyType::Go,
            Self::Google => UIReturnKeyType::Google,
            Self::Join => UIReturnKeyType::Join,
            Self::Next => UIReturnKeyType::Next,
            Self::Route => UIReturnKeyType::Route,
            Self::Search => UIReturnKeyType::Search,
            Self::Send => UIReturnKeyType::Send,
            Self::Yahoo => UIReturnKeyType::Yahoo,
            Self::Done => UIReturnKeyType::Done,
            Self::EmergencyCall => UIReturnKeyType::EmergencyCall,
            Self::Continue => UIReturnKeyType::Continue,
        }
    }
}

/// How the keyboard capitalizes typed text (`UITextAutocapitalizationType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Autocapitalization {
    /// Never.
    None,
    /// The first letter of every word.
    Words,
    /// The first letter of every sentence.
    #[default]
    Sentences,
    /// Every character.
    AllCharacters,
}

#[cfg(target_os = "ios")]
impl Autocapitalization {
    /// The `UITextAutocapitalizationType` this mode maps onto.
    #[must_use]
    pub(crate) const fn native(self) -> UITextAutocapitalizationType {
        match self {
            Self::None => UITextAutocapitalizationType::None,
            Self::Words => UITextAutocapitalizationType::Words,
            Self::Sentences => UITextAutocapitalizationType::Sentences,
            Self::AllCharacters => UITextAutocapitalizationType::AllCharacters,
        }
    }
}

/// Whether the keyboard corrects typed text (`UITextAutocorrectionType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Autocorrection {
    /// The system default for the keyboard.
    #[default]
    Default,
    /// Never correct.
    Disabled,
    /// Always correct.
    Enabled,
}

#[cfg(target_os = "ios")]
impl Autocorrection {
    /// The `UITextAutocorrectionType` this setting maps onto.
    #[must_use]
    pub(crate) const fn native(self) -> UITextAutocorrectionType {
        match self {
            Self::Default => UITextAutocorrectionType::Default,
            Self::Disabled => UITextAutocorrectionType::No,
            Self::Enabled => UITextAutocorrectionType::Yes,
        }
    }
}

/// The keyboard and editing hints a document asks for (`UITextInputTraits`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextInputTraits {
    /// The keyboard layout.
    pub keyboard_type: KeyboardType,
    /// The return key's label and action.
    pub return_key: ReturnKey,
    /// Whether typed text is hidden and kept out of suggestions.
    pub secure: bool,
    /// Whether typed text is corrected.
    pub autocorrection: Autocorrection,
    /// How typed text is capitalized.
    pub autocapitalization: Autocapitalization,
    /// What the field's content means, for autofill; `None` for free text.
    pub content_type: Option<ContentType>,
}

/// The document behind an [`InputView`], as `NSTextInputClient` and
/// `UITextInput` see it.
///
/// Every method runs on the main thread. Offsets and ranges count UTF-16
/// code units from the document's start; a range handed to a method is
/// within `0..=len()`.
pub trait TextInputClient {
    /// Whether an editor is focused. While it is not, the view reports no
    /// text, and hardware keys all reach the content as `Key` events instead
    /// of the text system.
    fn is_editing(&self) -> bool;

    /// Whether this client owns a full text document (`true`) rather than
    /// streaming keystrokes and IME compositions into an opaque surface
    /// (`false`).
    ///
    /// Document-owning clients consume editing keys (`Enter`, `Backspace`,
    /// `Delete`, navigation) through the platform text system and swallow
    /// committed keystrokes from [`SurfaceEvent::Key`]. Stream clients
    /// ([`StreamTextInputClient`]) own only an in-flight IME composition:
    /// while unmarked, hardware keys emit [`SurfaceEvent::Key`] (with the
    /// press delivered immediately before [`SurfaceEvent::TextInput`] for
    /// printable keys).
    fn owns_document(&self) -> bool {
        true
    }

    /// The keyboard the focused editor asks for. Read when the keyboard is
    /// shown and again after [`TextInputNotifier::reset`].
    fn traits(&self) -> TextInputTraits;

    /// The document's length.
    fn len(&self) -> usize;

    /// Whether the document is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The text in `range`.
    fn text(&self, range: Range<usize>) -> String;

    /// The selection; empty at the caret.
    fn selection(&self) -> Range<usize>;

    /// Moves the selection to `range`.
    fn set_selection(&self, range: Range<usize>);

    /// The marked (pre-edit) range, if an input method is composing.
    fn marked_range(&self) -> Option<Range<usize>>;

    /// Replaces the marked range — or the selection when nothing is marked —
    /// with `text` and marks the result. `selected` is the new selection,
    /// relative to the start of `text`.
    fn set_marked_text(&self, text: &str, selected: Range<usize>);

    /// Commits the marked text: it stays in the document and stops being
    /// marked.
    fn unmark_text(&self);

    /// Replaces `range` with `text` and collapses the selection after it.
    /// Marked text overlapping `range` is committed by the replacement and
    /// no longer marked.
    fn replace(&self, range: Range<usize>, text: &str);

    /// The rectangle of the first line of `range`, in the [`InputView`]'s
    /// logical coordinates.
    fn first_rect(&self, range: Range<usize>) -> Rect;

    /// The caret rectangle at `offset`, in the view's logical coordinates.
    fn caret_rect(&self, offset: usize) -> Rect;

    /// The rectangles covering `range`, one per line, in the view's logical
    /// coordinates.
    fn selection_rects(&self, range: Range<usize>) -> Vec<Rect>;

    /// The offset nearest `point`, in the view's logical coordinates.
    fn closest_offset(&self, point: kurbo::Point) -> usize;

    /// The editor's return-key action.
    fn perform_return(&self);

    /// Backward deletion (`deleteBackward:` / `deleteBackward`): removes the
    /// selection, else the grapheme cluster before the caret, and does nothing
    /// at the document start. Content that is not a document overrides it with
    /// what its own delete means.
    fn delete_backward(&self) {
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

    /// Forward deletion (`deleteForward:`): removes the selection, else the
    /// grapheme cluster after the caret, and does nothing at the document end.
    /// Content that is not a document overrides it with what its own forward
    /// delete means.
    fn delete_forward(&self) {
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
}

/// Announces changes the content makes to its document to the platform's
/// input method — `NSTextInputContext` on `AppKit`, `UITextInputDelegate` on
/// `UIKit`.
///
/// A change is bracketed: `will_change_*` before the document moves,
/// `did_change_*` after. Platform-initiated edits are never announced. The
/// notifier holds the view weakly; once the view is gone every call is a
/// no-op. Main thread only.
#[derive(Clone, Default)]
pub struct TextInputNotifier {
    view: Weak<InputView>,
}

impl fmt::Debug for TextInputNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextInputNotifier")
            .field("view_alive", &self.view.load().is_some())
            .finish()
    }
}

impl TextInputNotifier {
    pub(crate) const fn new(view: Weak<InputView>) -> Self {
        Self { view }
    }

    /// Runs `notify` against the view's input delegate and the view as the
    /// `UITextInput` the delegate is told about.
    #[cfg(target_os = "ios")]
    fn with_delegate(
        &self,
        notify: impl FnOnce(&ProtocolObject<dyn UITextInputDelegate>, &ProtocolObject<dyn UITextInput>),
    ) {
        let Some(view) = self.view.load() else {
            return;
        };
        let Some(delegate) = view.delegate() else {
            return;
        };
        notify(&delegate, ProtocolObject::from_ref(&*view));
    }

    /// The document's text is about to change.
    #[cfg_attr(
        target_os = "macos",
        expect(
            clippy::missing_const_for_fn,
            reason = "non-const on iOS where it notifies UITextInputDelegate"
        )
    )]
    pub fn will_change_text(&self) {
        #[cfg(target_os = "ios")]
        self.with_delegate(|delegate, input| delegate.textWillChange(Some(input)));
        #[cfg(target_os = "macos")]
        let _ = self;
    }

    /// The document's text changed.
    pub fn did_change_text(&self) {
        #[cfg(target_os = "ios")]
        self.with_delegate(|delegate, input| delegate.textDidChange(Some(input)));
        #[cfg(target_os = "macos")]
        if let Some(view) = self.view.load() {
            view.invalidate_character_coordinates();
        }
    }

    /// The selection is about to change.
    #[cfg_attr(
        target_os = "macos",
        expect(
            clippy::missing_const_for_fn,
            reason = "non-const on iOS where it notifies UITextInputDelegate"
        )
    )]
    pub fn will_change_selection(&self) {
        #[cfg(target_os = "ios")]
        self.with_delegate(|delegate, input| delegate.selectionWillChange(Some(input)));
        #[cfg(target_os = "macos")]
        let _ = self;
    }

    /// The selection changed.
    pub fn did_change_selection(&self) {
        #[cfg(target_os = "ios")]
        self.with_delegate(|delegate, input| delegate.selectionDidChange(Some(input)));
        #[cfg(target_os = "macos")]
        if let Some(view) = self.view.load() {
            view.invalidate_character_coordinates();
        }
    }

    /// The document's identity changed — a different editor took focus, so
    /// nothing the input method knows applies any more. On `AppKit`, the
    /// input context discards its marked text and invalidates character
    /// coordinates; on `UIKit`, the keyboard reloads against the client's
    /// traits, and a composition left over from the previous document is
    /// committed away.
    pub fn reset(&self) {
        let Some(view) = self.view.load() else {
            return;
        };
        #[cfg(target_os = "ios")]
        {
            self.will_change_text();
            view.unmark_document();
            self.did_change_text();
            view.reloadInputViews();
        }
        #[cfg(target_os = "macos")]
        {
            view.discard_marked_text();
        }
    }
}

/// How far back, in UTF-16 code units, a grapheme cluster is looked for. A
/// cluster longer than this (a ZWJ family sequence is under 30) is split at
/// the window's edge.
const GRAPHEME_WINDOW: usize = 64;

/// The grapheme cluster ending at `offset` (`offset > 0`), in UTF-16 units.
///
/// `NSString`'s composed-character-sequence rules are Apple's own notion of
/// "one character" for deletion and cursor movement, so a surrogate pair, a
/// base with combining marks and an emoji ZWJ sequence each delete whole.
pub fn previous_grapheme<C: TextInputClient + ?Sized>(client: &C, offset: usize) -> Range<usize> {
    let window_start = offset.saturating_sub(GRAPHEME_WINDOW);
    let text = NSString::from_str(&client.text(window_start..offset));
    let length = text.length();
    if length == 0 {
        return offset.saturating_sub(1)..offset;
    }
    let cluster = text.rangeOfComposedCharacterSequenceAtIndex(length - 1);
    (window_start + cluster.location)..offset
}

/// The grapheme cluster starting at `offset` (`offset < len`), in UTF-16
/// units.
pub fn next_grapheme<C: TextInputClient + ?Sized>(client: &C, offset: usize) -> Range<usize> {
    let window_end = offset.saturating_add(GRAPHEME_WINDOW).min(client.len());
    let text = NSString::from_str(&client.text(offset..window_end));
    if text.length() == 0 {
        return offset..offset;
    }
    let cluster = text.rangeOfComposedCharacterSequenceAtIndex(0);
    offset..(offset + cluster.length)
}

/// The composition the input method is marking, in UTF-16 units.
#[derive(Debug, Default)]
struct Marked {
    text: String,
    /// The selection within `text`.
    selected: Range<usize>,
}

/// A [`TextInputClient`] for surfaces that consume text as an event stream
/// rather than owning a queryable document.
///
/// The only text the client holds is the input method's active marked
/// (pre-edit) range. Platform text edits and compositions are forwarded as
/// [`SurfaceEvent`]s through `deliver`, while candidate-window placement reads
/// the surface's caret rectangle (falling back to the host [`InputView`]'s
/// bounds when available).
pub struct StreamTextInputClient {
    deliver: Rc<dyn Fn(SurfaceEvent)>,
    caret: Box<dyn Fn() -> Option<Rect>>,
    view: Weak<InputView>,
    marked: RefCell<Option<Marked>>,
}

impl fmt::Debug for StreamTextInputClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamTextInputClient")
            .field("view_alive", &self.view.load().is_some())
            .field("marked", &self.marked)
            .finish_non_exhaustive()
    }
}

impl StreamTextInputClient {
    /// Creates a stream client delivering events through `deliver`, placing
    /// the input method UI at `caret` and falling back to `view`'s bounds.
    #[must_use]
    pub fn new(
        deliver: Rc<dyn Fn(SurfaceEvent)>,
        caret: impl Fn() -> Option<Rect> + 'static,
        view: &InputView,
    ) -> Self {
        Self {
            deliver,
            caret: Box::new(caret),
            view: Weak::new(view),
            marked: RefCell::new(None),
        }
    }

    /// Creates a stream client without a fallback [`InputView`] reference.
    ///
    /// When `caret` returns `None`, geometry queries report [`Rect::ZERO`].
    #[must_use]
    pub fn new_detached(
        deliver: Rc<dyn Fn(SurfaceEvent)>,
        caret: impl Fn() -> Option<Rect> + 'static,
    ) -> Self {
        Self {
            deliver,
            caret: Box::new(caret),
            view: Weak::default(),
            marked: RefCell::new(None),
        }
    }

    /// Drops any local marked-text state without emitting a synthetic commit.
    pub fn clear_marked(&self) {
        self.marked.take();
    }

    fn place(&self) -> Rect {
        (self.caret)().unwrap_or_else(|| {
            self.view.load().map_or(Rect::ZERO, |view| {
                let bounds = view.bounds();
                Rect::new(
                    bounds.origin.x,
                    bounds.origin.y,
                    bounds.size.width,
                    bounds.size.height,
                )
            })
        })
    }
}

/// `text` as UTF-16 code units, sliced to `range`.
fn utf16_slice(text: &str, range: Range<usize>) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = range.start.min(units.len());
    let end = range.end.min(units.len()).max(start);
    String::from_utf16_lossy(&units[start..end])
}

/// The byte offset of `utf16_offset` code units into `text`.
fn byte_offset(text: &str, utf16_offset: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= utf16_offset {
            return byte;
        }
        units += ch.len_utf16();
    }
    text.len()
}

impl TextInputClient for StreamTextInputClient {
    fn is_editing(&self) -> bool {
        (self.caret)().is_some() || self.marked.borrow().is_some()
    }

    fn owns_document(&self) -> bool {
        false
    }

    fn traits(&self) -> TextInputTraits {
        TextInputTraits::default()
    }

    fn len(&self) -> usize {
        self.marked
            .borrow()
            .as_ref()
            .map_or(0, |marked| marked.text.encode_utf16().count())
    }

    fn text(&self, range: Range<usize>) -> String {
        self.marked
            .borrow()
            .as_ref()
            .map_or_else(String::new, |marked| utf16_slice(&marked.text, range))
    }

    fn selection(&self) -> Range<usize> {
        self.marked
            .borrow()
            .as_ref()
            .map_or(0..0, |marked| marked.selected.clone())
    }

    fn set_selection(&self, range: Range<usize>) {
        if let Some(marked) = self.marked.borrow_mut().as_mut() {
            marked.selected = range;
        }
    }

    fn marked_range(&self) -> Option<Range<usize>> {
        let len = self.len();
        (len > 0).then_some(0..len)
    }

    fn set_marked_text(&self, text: &str, selected: Range<usize>) {
        let started = self.marked.borrow().is_none();
        let caret = byte_offset(text, selected.start);
        self.marked.replace(Some(Marked {
            text: text.to_owned(),
            selected,
        }));
        if started {
            (self.deliver)(SurfaceEvent::CompositionStart);
        }
        (self.deliver)(SurfaceEvent::CompositionUpdate {
            text: text.to_owned(),
            caret: Some(caret),
        });
    }

    fn unmark_text(&self) {
        if let Some(marked) = self.marked.take() {
            (self.deliver)(SurfaceEvent::CompositionCommit(marked.text));
        }
    }

    fn replace(&self, _range: Range<usize>, text: &str) {
        let composing = self.marked.take().is_some();
        (self.deliver)(match (composing, text.is_empty()) {
            (true, true) => SurfaceEvent::CompositionCancel,
            (true, false) => SurfaceEvent::CompositionCommit(text.to_owned()),
            (false, _) => SurfaceEvent::TextInput(text.to_owned()),
        });
    }

    fn delete_backward(&self) {
        let Some(marked) = self
            .marked
            .borrow()
            .as_ref()
            .map(|marked| (marked.text.clone(), marked.selected.clone()))
        else {
            // Outside a composition the surface owns its own buffer: soft
            // keyboard backspace reaches it as a Backspace key pair.
            for pressed in [true, false] {
                (self.deliver)(SurfaceEvent::Key {
                    pressed,
                    key: Key::Named(NamedKey::Backspace),
                    code: Code::Backspace,
                    modifiers: Modifiers::empty(),
                    repeat: false,
                });
            }
            return;
        };
        let (text, selected) = marked;
        let range = if selected.is_empty() {
            if selected.start == 0 {
                return;
            }
            previous_grapheme(self, selected.start)
        } else {
            selected
        };
        let mut units: Vec<u16> = text.encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        units.drain(start..end);
        if units.is_empty() {
            self.marked.replace(None);
            (self.deliver)(SurfaceEvent::CompositionCancel);
            return;
        }
        let text = String::from_utf16_lossy(&units);
        let caret = byte_offset(&text, start);
        self.marked.replace(Some(Marked {
            text: text.clone(),
            selected: start..start,
        }));
        (self.deliver)(SurfaceEvent::CompositionUpdate {
            text,
            caret: Some(caret),
        });
    }

    fn delete_forward(&self) {
        let Some(marked) = self
            .marked
            .borrow()
            .as_ref()
            .map(|marked| (marked.text.clone(), marked.selected.clone()))
        else {
            for pressed in [true, false] {
                (self.deliver)(SurfaceEvent::Key {
                    pressed,
                    key: Key::Named(NamedKey::Delete),
                    code: Code::Delete,
                    modifiers: Modifiers::empty(),
                    repeat: false,
                });
            }
            return;
        };
        let (text, selected) = marked;
        let len = text.encode_utf16().count();
        let range = if selected.is_empty() {
            if selected.end >= len {
                return;
            }
            next_grapheme(self, selected.end)
        } else {
            selected
        };
        let mut units: Vec<u16> = text.encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        units.drain(start..end);
        if units.is_empty() {
            self.marked.replace(None);
            (self.deliver)(SurfaceEvent::CompositionCancel);
            return;
        }
        let text = String::from_utf16_lossy(&units);
        let caret = byte_offset(&text, start);
        self.marked.replace(Some(Marked {
            text: text.clone(),
            selected: start..start,
        }));
        (self.deliver)(SurfaceEvent::CompositionUpdate {
            text,
            caret: Some(caret),
        });
    }

    fn first_rect(&self, _range: Range<usize>) -> Rect {
        self.place()
    }

    fn caret_rect(&self, _offset: usize) -> Rect {
        self.place()
    }

    fn selection_rects(&self, _range: Range<usize>) -> Vec<Rect> {
        Vec::new()
    }

    fn closest_offset(&self, _point: kurbo::Point) -> usize {
        self.selection().start
    }

    fn perform_return(&self) {
        if self.marked.borrow().is_some() {
            self.unmark_text();
            return;
        }
        for pressed in [true, false] {
            (self.deliver)(SurfaceEvent::Key {
                pressed,
                key: Key::Named(NamedKey::Enter),
                code: Code::Enter,
                modifiers: Modifiers::empty(),
                repeat: false,
            });
        }
    }
}
