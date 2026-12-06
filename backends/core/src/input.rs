//! Platform-agnostic input event vocabulary shared by every backend.

use std::path::PathBuf;

/// Gesture/touch lifecycle phase mapped from the platform event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed touch lifecycle that every platform event stream maps onto"
)]
pub enum TouchPhase {
    /// The pointer made contact or a button was pressed.
    Started,
    /// The pointer moved while active.
    Moved,
    /// The pointer lifted or the button was released.
    Ended,
    /// The platform cancelled the touch sequence (e.g. system gesture takeover).
    Cancelled,
}

/// Input button mapped from a platform pointer event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed pointer button vocabulary; a new button must reach every backend's input routing"
)]
pub enum PointerButton {
    /// The primary button — the left button for right-handed mice.
    Primary,
    /// The secondary button — the right button for right-handed mice.
    Secondary,
    /// The middle (wheel) button.
    Middle,
    /// The back navigation button.
    Back,
    /// The forward navigation button.
    Forward,
    /// Another button identified by its platform button number.
    Other(u16),
}

/// Physical pointer source reported by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed pointer device vocabulary every backend routes"
)]
pub enum PointerKind {
    /// A mouse pointer.
    Mouse,
    /// A touch contact.
    Touch,
    /// A pen or stylus.
    Pen,
}

/// Input key state mapped from a platform keyboard event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed: a key is pressed or released"
)]
pub enum KeyState {
    /// The button or contact is down.
    Pressed,
    /// The button or contact is up.
    Released,
}

/// Platform-agnostic key identifier.
///
/// This is the vocabulary `WaterUI`'s own widgets and the embedded browser
/// bridges match on. New code should read [`InputEvent::Key`]'s `logical_key`
/// and `physical_code` instead — the W3C UI Events pair, which is what GPU
/// surfaces receive and what the browser engines will move to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed key identity shape every backend maps platform keys onto"
)]
pub enum KeyCode {
    /// A printable character key, as the layout resolved it.
    Character(String),
    /// A named (non-printable) key, as the layout resolved it.
    Named(String),
    /// A key the layout could not identify.
    Unidentified,
}

impl KeyCode {
    /// The W3C UI Events logical key this identifier denotes.
    ///
    /// A producer holding the platform's own key event maps that directly into
    /// [`InputEvent::Key`]'s `logical_key`, which is strictly better. This is
    /// for the synthetic keystrokes a test driver injects, where the
    /// identifier is the only thing there is.
    #[must_use]
    pub fn to_w3c_key(&self) -> keyboard_types::Key {
        let unidentified = keyboard_types::Key::Named(keyboard_types::NamedKey::Unidentified);
        match self {
            Self::Character(value) => keyboard_types::Key::Character(value.clone()),
            // The W3C vocabulary has no named "Space": it is the character the
            // key types.
            Self::Named(value) if value == "Space" => {
                keyboard_types::Key::Character(" ".to_owned())
            }
            Self::Named(value) => value.parse().unwrap_or(unidentified),
            Self::Unidentified => unidentified,
        }
    }
}

/// Active key modifiers snapshot.
// The fields mirror `keyboard_types::Modifiers`' fixed four-flag set rather
// than an evolving state machine, so per-flag bools are the honest shape.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    /// Whether a Shift modifier was held.
    pub shift: bool,
    /// Whether a Control modifier was held.
    pub control: bool,
    /// Whether an Alt/Option modifier was held.
    pub alt: bool,
    /// Whether a platform-command modifier (Super/Windows/Command) was held.
    pub super_key: bool,
}

impl From<Modifiers> for keyboard_types::Modifiers {
    fn from(modifiers: Modifiers) -> Self {
        let mut result = Self::empty();
        result.set(Self::SHIFT, modifiers.shift);
        result.set(Self::CONTROL, modifiers.control);
        result.set(Self::ALT, modifiers.alt);
        result.set(Self::META, modifiers.super_key);
        result
    }
}

impl From<keyboard_types::Modifiers> for Modifiers {
    fn from(modifiers: keyboard_types::Modifiers) -> Self {
        Self {
            shift: modifiers.contains(keyboard_types::Modifiers::SHIFT),
            control: modifiers.contains(keyboard_types::Modifiers::CONTROL),
            alt: modifiers.contains(keyboard_types::Modifiers::ALT),
            super_key: modifiers.contains(keyboard_types::Modifiers::META),
        }
    }
}

/// Input events emitted by a windowing backend.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the input vocabulary every backend handles in full; a new event must fail to compile wherever it is not routed"
)]
pub enum InputEvent {
    /// A pointer button pressed or a contact started.
    PointerDown {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The button that changed.
        button: PointerButton,
    },
    /// A pointer button released or a contact ended.
    PointerUp {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The button that changed.
        button: PointerButton,
    },
    /// A pointer or contact moved.
    PointerMove {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
    },
    /// The platform cancelled the pointer stream.
    PointerCancel {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
    },
    /// The pointer moved while a button was held (drag).
    Moved {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
    },
    /// A scroll wheel or scroll gesture step.
    Scroll {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// Horizontal scroll delta; winit's sign is positive when the content moves right,
        /// revealing content to the left.
        dx: f32,
        /// Vertical scroll delta; winit's sign is positive when the content moves down,
        /// revealing content above.
        dy: f32,
        /// Whether the deltas are in lines (`true`) or pixels (`false`).
        is_line_delta: bool,
    },
    /// A two-finger trackpad pan gesture.
    TrackpadPan {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// Horizontal scroll delta; winit's sign is positive when the content moves right,
        /// revealing content to the left.
        dx: f32,
        /// Vertical scroll delta; winit's sign is positive when the content moves down,
        /// revealing content above.
        dy: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// A trackpad pinch magnification gesture.
    Magnification {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The fractional scale change since the previous event; the gesture
        /// engine multiplies the running scale by `1 + delta`.
        delta: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// A trackpad rotation gesture.
    Rotation {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The angle change since the previous event, in radians, clockwise
        /// positive in the top-left (y-down) window coordinates.
        delta: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// Text inserted through a non-key input source.
    TextInput {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// Text that is the `text` payload of the [`InputEvent::Key`] press
    /// immediately preceding it — the web platform's `keydown` →
    /// `beforeinput` pair, in that order. A press a key handler consumed
    /// suppresses this event at dispatch. Distinct from [`InputEvent::TextInput`],
    /// which carries text with no key origin (synthetic pushes, test
    /// drivers) and is never suppressed.
    KeyText {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// A key state changed.
    Key {
        /// The logical key.
        key: KeyCode,
        /// The logical key in the W3C UI Events vocabulary — what the layout
        /// and modifiers produce. Unlike `key`, this is never suppressed when
        /// the same keystroke also produces text: an embedded engine needs the
        /// real `keydown` alongside the insertion, exactly as the web does.
        logical_key: keyboard_types::Key,
        /// The physical key in the W3C UI Events vocabulary — where it sits on
        /// the keyboard, independent of layout.
        physical_code: keyboard_types::Code,
        /// Whether the platform generated this press by auto-repeat.
        repeat: bool,
        /// Whether the key went down (`Pressed`) or came up (`Released`).
        state: KeyState,
        /// The modifier state at the moment of the event.
        modifiers: Modifiers,
    },
    /// A focus-change replay released a key that was held: winit resends
    /// every held key as a synthetic release when the window loses focus
    /// (on X11, at `XI_FocusOut`). The press it belonged to is aborted, not
    /// completed — the armed keyboard activation and its pressed affordance
    /// come down without firing an action, so a real release arriving later
    /// finds nothing stale left to activate.
    KeyboardCancel,
    /// The platform's paste command targeted the focused content, carrying
    /// the pasteboard's text: what a host whose text system turns the paste
    /// shortcut into a command (`UIKit`'s `paste:`) delivers in place of the
    /// shortcut's key press and release.
    Paste {
        /// The pasteboard's text.
        text: String,
    },
    /// The modifier set changed; carries the new [`Modifiers`].
    ModifiersChanged(Modifiers),
    /// An IME composition is in progress; carries the pre-edit text.
    ImePreedit {
        /// The inserted, committed, or composed text.
        text: String,
        /// Caret offset within `text`, in bytes, when the platform reports one.
        caret: Option<usize>,
    },
    /// The IME committed text.
    ImeCommit {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// IME input was disabled for the focused target.
    ImeDisabled,
    /// The window's logical size changed.
    Resize {
        /// New logical width, in pixels.
        width: u32,
        /// New logical height, in pixels.
        height: u32,
    },
    /// The OS window gained (`true`) or lost (`false`) focus.
    ///
    /// This is the window's own activation, not a focus move inside it:
    /// keyboard focus stays where it was, and the surface holding it is
    /// told focus left and returned so it can report the transition (a
    /// terminal's DECSET 1004 focus tracking, for one).
    Focused(bool),
    /// The window server reports the window's maximized flag — carried with
    /// the `Resized` a chrome-driven maximize or restore produces, so the
    /// app-side `Window::state` binding tracks the real window instead of
    /// drifting when the user toggles maximization through the titlebar.
    Maximized(bool),
    /// The user asked the OS to close the window.
    CloseRequested,
    /// One file of an OS file drag is hovering the window (winit
    /// `WindowEvent::HoveredFile`). winit emits one event per file of the
    /// drag; the runner collects them into the drag's single `Files`
    /// payload.
    FileHovered {
        /// Path of the dragged or dropped file.
        path: PathBuf,
    },
    /// An OS file drag left the window or ended without a drop (winit
    /// `WindowEvent::HoveredFileCancelled`).
    FileHoverCancelled,
    /// One file of an OS file drag was dropped on the window (winit
    /// `WindowEvent::DroppedFile`). winit emits one event per file of the
    /// drop.
    FileDropped {
        /// Path of the dragged or dropped file.
        path: PathBuf,
    },
    /// A system back gesture, or a discrete back invocation such as the
    /// platform back button.
    BackNavigation(BackNavigation),
}

/// Which screen edge a system back gesture started from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed: a back gesture starts from the left edge, the right edge, or no edge"
)]
pub enum BackEdge {
    /// The gesture started at the leading edge.
    Left,
    /// The gesture started at the trailing edge.
    Right,
    /// The gesture has no swipe edge.
    ///
    /// A back button that still drives the predictive-back animation reports
    /// this. The pop does not depend on an edge.
    None,
}

/// One phase of a system back gesture or a discrete back invocation.
///
/// A predictive gesture is `Started`, zero or more `Progressed` reports, then
/// either `Cancelled` or `Invoked`. A back button may begin that gesture with
/// [`BackEdge::None`], or, on a platform that has no progress to report,
/// deliver `Invoked` alone.
#[derive(Debug, Clone, Copy, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed back-gesture lifecycle every backend reports"
)]
pub enum BackNavigation {
    /// The platform began a predictive back gesture from `edge`.
    Started {
        /// The edge the gesture started from.
        edge: BackEdge,
    },
    /// The gesture's progress, in `0..=1`, as the platform reports it.
    Progressed {
        /// Progress from the gesture's start (`0`) toward a commit (`1`).
        progress: f64,
    },
    /// The platform cancelled the gesture.
    Cancelled,
    /// The platform committed the gesture, or a back button was pressed.
    Invoked,
}
