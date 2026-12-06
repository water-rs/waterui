//! A scenario event in the input vocabulary offscreen sessions take.

use waterui_backend_core::input::{InputEvent, PointerButton, PointerKind};

use crate::run::{ScenarioEvent, ScenarioEventKind, ScenarioPointerButton};

impl From<ScenarioPointerButton> for PointerButton {
    fn from(button: ScenarioPointerButton) -> Self {
        match button {
            ScenarioPointerButton::Primary => Self::Primary,
            ScenarioPointerButton::Secondary => Self::Secondary,
            ScenarioPointerButton::Middle => Self::Middle,
        }
    }
}

/// A scenario drives one mouse pointer.
impl From<ScenarioEvent> for InputEvent {
    fn from(event: ScenarioEvent) -> Self {
        let (x, y) = (event.x(), event.y());
        match event.kind() {
            ScenarioEventKind::PointerMove => Self::PointerMove {
                id: 0,
                kind: PointerKind::Mouse,
                x,
                y,
            },
            ScenarioEventKind::PointerDown => Self::PointerDown {
                id: 0,
                kind: PointerKind::Mouse,
                x,
                y,
                button: event.button().into(),
            },
            ScenarioEventKind::PointerUp => Self::PointerUp {
                id: 0,
                kind: PointerKind::Mouse,
                x,
                y,
                button: event.button().into(),
            },
            ScenarioEventKind::PointerCancel => Self::PointerCancel {
                id: 0,
                kind: PointerKind::Mouse,
            },
            ScenarioEventKind::Scroll => Self::Scroll {
                x,
                y,
                dx: event.dx(),
                dy: event.dy(),
                is_line_delta: event.is_line_delta(),
            },
        }
    }
}
