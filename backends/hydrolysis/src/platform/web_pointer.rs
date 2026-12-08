//! Browser pointer capture and release-lifecycle state machine.
//!
//! Tracks active presses started on `#waterui-root` so releases or cancellations
//! that land outside the root element (e.g. past the viewport edge while dragging
//! a scrollbar thumb, over a hosted child element, on unexpected capture loss,
//! on window blur, or after a missed out-of-window mouse release) always end the
//! press in Hydrolysis without interfering with input owned by hosted elements.

use super::{InputEvent, PointerButton, PointerKind};

/// Outcome of handling a `pointerdown` event on `#waterui-root`.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerDownResult {
    /// Input event to enqueue for Hydrolysis.
    pub event: InputEvent,
    /// Whether the DOM host should call `root.setPointerCapture(pointer_id)`.
    pub capture: bool,
}

/// Events emitted by handling a `pointermove` event on `#waterui-root`.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerMoveEvents {
    /// Optional cancellation emitted before the move when a tracked mouse
    /// pointer returns with no buttons pressed (`event.buttons() == 0`).
    pub cancel: Option<InputEvent>,
    /// Optional pointer-move event to enqueue.
    pub move_event: Option<InputEvent>,
}

impl PointerMoveEvents {
    pub const fn is_empty(&self) -> bool {
        self.cancel.is_none() && self.move_event.is_none()
    }

    pub fn push_into(self, out: &mut Vec<InputEvent>) {
        if let Some(cancel) = self.cancel {
            out.push(cancel);
        }
        if let Some(move_event) = self.move_event {
            out.push(move_event);
        }
    }
}

/// Active pointer stream tracker for the browser root element.
#[derive(Debug, Default)]
pub struct WebPointerTracker {
    active: Vec<(u64, PointerKind)>,
}

impl WebPointerTracker {
    fn is_active(&self, id: u64, kind: PointerKind) -> bool {
        self.active.contains(&(id, kind))
    }

    fn insert(&mut self, id: u64, kind: PointerKind) {
        if !self.is_active(id, kind) {
            self.active.push((id, kind));
        }
    }

    fn remove(&mut self, id: u64, kind: PointerKind) -> bool {
        let Some(index) = self.active.iter().position(|entry| *entry == (id, kind)) else {
            return false;
        };
        self.active.swap_remove(index);
        true
    }

    /// Handles `pointerdown` on `#waterui-root`.
    ///
    /// Events targeting a hosted descendant are ignored so the hosted element
    /// keeps its own input. Trusted presses on `#waterui-root` request pointer
    /// capture so drags remain tracked even past the viewport edge.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the flattened DOM PointerEvent fields without allocating an intermediate wrapper"
    )]
    pub fn on_root_pointer_down(
        &mut self,
        id: u64,
        kind: PointerKind,
        x: f32,
        y: f32,
        button: PointerButton,
        targets_root: bool,
        is_trusted: bool,
    ) -> Option<PointerDownResult> {
        if !targets_root {
            return None;
        }
        self.insert(id, kind);
        Some(PointerDownResult {
            event: InputEvent::PointerDown {
                id,
                kind,
                x,
                y,
                button,
            },
            capture: is_trusted,
        })
    }

    /// Handles `pointermove` on `#waterui-root`.
    ///
    /// If a tracked mouse pointer arrives with `buttons == 0`, its release was
    /// missed outside the browser viewport: emit `PointerCancel` first to end
    /// the stuck drag, then forward hover motion when targeting `#waterui-root`.
    pub fn on_root_pointer_move(
        &mut self,
        id: u64,
        kind: PointerKind,
        x: f32,
        y: f32,
        buttons: u16,
        targets_root: bool,
    ) -> PointerMoveEvents {
        let active = self.is_active(id, kind);
        if !targets_root && !active {
            return PointerMoveEvents {
                cancel: None,
                move_event: None,
            };
        }
        if active && kind == PointerKind::Mouse && buttons == 0 {
            self.remove(id, kind);
            return PointerMoveEvents {
                cancel: Some(InputEvent::PointerCancel { id, kind }),
                move_event: targets_root.then_some(InputEvent::PointerMove { id, kind, x, y }),
            };
        }
        PointerMoveEvents {
            cancel: None,
            move_event: Some(InputEvent::PointerMove { id, kind, x, y }),
        }
    }

    /// Handles `pointerup` on `#waterui-root`.
    ///
    /// A release belonging to a pointer tracked by `#waterui-root` is always
    /// delivered even if it bubbled from a hosted child element; releases for
    /// presses that originated inside a hosted element are ignored.
    pub fn on_root_pointer_up(
        &mut self,
        id: u64,
        kind: PointerKind,
        x: f32,
        y: f32,
        button: PointerButton,
        targets_root: bool,
    ) -> Option<InputEvent> {
        let was_active = self.remove(id, kind);
        if !targets_root && !was_active {
            return None;
        }
        Some(InputEvent::PointerUp {
            id,
            kind,
            x,
            y,
            button,
        })
    }

    /// Handles bubbling `pointerup` on `window` for active presses that never
    /// reached `#waterui-root` (for example an uncaptured press released
    /// outside `#waterui-root`).
    pub fn on_window_pointer_up(
        &mut self,
        id: u64,
        kind: PointerKind,
        x: f32,
        y: f32,
        button: PointerButton,
    ) -> Option<InputEvent> {
        self.remove(id, kind).then_some(InputEvent::PointerUp {
            id,
            kind,
            x,
            y,
            button,
        })
    }

    /// Handles `pointercancel` on `#waterui-root`.
    pub fn on_root_pointer_cancel(
        &mut self,
        id: u64,
        kind: PointerKind,
        targets_root: bool,
    ) -> Option<InputEvent> {
        let was_active = self.remove(id, kind);
        if !targets_root && !was_active {
            return None;
        }
        Some(InputEvent::PointerCancel { id, kind })
    }

    /// Handles bubbling `pointercancel` on `window` for active presses that
    /// never reached `#waterui-root`.
    pub fn on_window_pointer_cancel(&mut self, id: u64, kind: PointerKind) -> Option<InputEvent> {
        self.remove(id, kind)
            .then_some(InputEvent::PointerCancel { id, kind })
    }

    /// Handles `lostpointercapture` on `#waterui-root`.
    ///
    /// Per the W3C Pointer Events specification, normal `pointerup` and
    /// `pointercancel` fire before `lostpointercapture`, so those have already
    /// removed the pointer and this returns `None`. If capture is lost
    /// unexpectedly mid-drag without a release, this emits `PointerCancel`.
    pub fn on_lost_pointer_capture(&mut self, id: u64, kind: PointerKind) -> Option<InputEvent> {
        self.remove(id, kind)
            .then_some(InputEvent::PointerCancel { id, kind })
    }

    /// Handles `window` `blur`: cancels any pointer streams still active when
    /// the browser window loses focus mid-drag.
    pub fn on_window_blur(&mut self) -> Vec<InputEvent> {
        self.active
            .drain(..)
            .map(|(id, kind)| InputEvent::PointerCancel { id, kind })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_root_press_requests_capture_and_normal_release_ignores_lostpointercapture() {
        let mut tracker = WebPointerTracker::default();
        let down = tracker
            .on_root_pointer_down(
                1,
                PointerKind::Mouse,
                315.0,
                20.0,
                PointerButton::Primary,
                true,
                true,
            )
            .expect("root press emits PointerDown");
        assert!(down.capture);
        assert_eq!(
            down.event,
            InputEvent::PointerDown {
                id: 1,
                kind: PointerKind::Mouse,
                x: 315.0,
                y: 20.0,
                button: PointerButton::Primary,
            }
        );

        let moved = tracker.on_root_pointer_move(1, PointerKind::Mouse, 325.0, 120.0, 1, true);
        assert_eq!(moved.cancel, None);
        assert_eq!(
            moved.move_event,
            Some(InputEvent::PointerMove {
                id: 1,
                kind: PointerKind::Mouse,
                x: 325.0,
                y: 120.0,
            })
        );

        let up = tracker.on_root_pointer_up(
            1,
            PointerKind::Mouse,
            325.0,
            120.0,
            PointerButton::Primary,
            true,
        );
        assert_eq!(
            up,
            Some(InputEvent::PointerUp {
                id: 1,
                kind: PointerKind::Mouse,
                x: 325.0,
                y: 120.0,
                button: PointerButton::Primary,
            })
        );

        // Window bubbling pointerup and subsequent lostpointercapture are no-ops.
        assert_eq!(
            tracker.on_window_pointer_up(
                1,
                PointerKind::Mouse,
                325.0,
                120.0,
                PointerButton::Primary
            ),
            None
        );
        assert_eq!(tracker.on_lost_pointer_capture(1, PointerKind::Mouse), None);
    }

    #[test]
    fn release_outside_root_or_over_child_still_ends_active_drag() {
        let mut tracker = WebPointerTracker::default();
        let down = tracker
            .on_root_pointer_down(
                1,
                PointerKind::Mouse,
                315.0,
                20.0,
                PointerButton::Primary,
                true,
                false,
            )
            .expect("synthetic redirected press still tracks active pointer");
        assert!(!down.capture);

        // Released over a hosted child element inside root (`targets_root == false`):
        let up = tracker.on_root_pointer_up(
            1,
            PointerKind::Mouse,
            120.0,
            80.0,
            PointerButton::Primary,
            false,
        );
        assert_eq!(
            up,
            Some(InputEvent::PointerUp {
                id: 1,
                kind: PointerKind::Mouse,
                x: 120.0,
                y: 80.0,
                button: PointerButton::Primary,
            })
        );

        // Released completely outside root (delivered only to window):
        let _ = tracker.on_root_pointer_down(
            1,
            PointerKind::Mouse,
            315.0,
            20.0,
            PointerButton::Primary,
            true,
            true,
        );
        let up = tracker.on_window_pointer_up(
            1,
            PointerKind::Mouse,
            400.0,
            90.0,
            PointerButton::Primary,
        );
        assert_eq!(
            up,
            Some(InputEvent::PointerUp {
                id: 1,
                kind: PointerKind::Mouse,
                x: 400.0,
                y: 90.0,
                button: PointerButton::Primary,
            })
        );
    }

    #[test]
    fn unexpected_capture_loss_and_window_blur_cancel_active_drag() {
        let mut tracker = WebPointerTracker::default();
        let _ = tracker.on_root_pointer_down(
            1,
            PointerKind::Mouse,
            315.0,
            20.0,
            PointerButton::Primary,
            true,
            true,
        );
        assert_eq!(
            tracker.on_lost_pointer_capture(1, PointerKind::Mouse),
            Some(InputEvent::PointerCancel {
                id: 1,
                kind: PointerKind::Mouse,
            })
        );
        assert_eq!(tracker.on_lost_pointer_capture(1, PointerKind::Mouse), None);

        let _ = tracker.on_root_pointer_down(
            2,
            PointerKind::Touch,
            50.0,
            60.0,
            PointerButton::Primary,
            true,
            true,
        );
        assert_eq!(
            tracker.on_window_blur(),
            vec![InputEvent::PointerCancel {
                id: 2,
                kind: PointerKind::Touch,
            }]
        );
        assert_eq!(tracker.on_window_blur(), Vec::new());
    }

    #[test]
    fn mouse_move_with_zero_buttons_cancels_missed_out_of_window_release() {
        let mut tracker = WebPointerTracker::default();
        let _ = tracker.on_root_pointer_down(
            1,
            PointerKind::Mouse,
            315.0,
            20.0,
            PointerButton::Primary,
            true,
            true,
        );

        // Mouse button was released outside the window without pointerup or blur,
        // and the cursor later re-enters #waterui-root with buttons == 0.
        let mut emitted = Vec::new();
        tracker
            .on_root_pointer_move(1, PointerKind::Mouse, 200.0, 100.0, 0, true)
            .push_into(&mut emitted);
        assert_eq!(
            emitted,
            vec![
                InputEvent::PointerCancel {
                    id: 1,
                    kind: PointerKind::Mouse,
                },
                InputEvent::PointerMove {
                    id: 1,
                    kind: PointerKind::Mouse,
                    x: 200.0,
                    y: 100.0,
                },
            ]
        );

        // Subsequent hover moves emit only PointerMove.
        let hover = tracker.on_root_pointer_move(1, PointerKind::Mouse, 180.0, 100.0, 0, true);
        assert_eq!(hover.cancel, None);
        assert_eq!(
            hover.move_event,
            Some(InputEvent::PointerMove {
                id: 1,
                kind: PointerKind::Mouse,
                x: 180.0,
                y: 100.0,
            })
        );
    }

    #[test]
    fn pointer_cancel_on_root_and_window_ends_active_drag_once() {
        let mut tracker = WebPointerTracker::default();
        let _ = tracker.on_root_pointer_down(
            1,
            PointerKind::Touch,
            20.0,
            30.0,
            PointerButton::Primary,
            true,
            true,
        );
        assert_eq!(
            tracker.on_root_pointer_cancel(1, PointerKind::Touch, false),
            Some(InputEvent::PointerCancel {
                id: 1,
                kind: PointerKind::Touch,
            })
        );
        assert_eq!(
            tracker.on_window_pointer_cancel(1, PointerKind::Touch),
            None
        );

        let _ = tracker.on_root_pointer_down(
            2,
            PointerKind::Touch,
            20.0,
            30.0,
            PointerButton::Primary,
            true,
            true,
        );
        assert_eq!(
            tracker.on_window_pointer_cancel(2, PointerKind::Touch),
            Some(InputEvent::PointerCancel {
                id: 2,
                kind: PointerKind::Touch,
            })
        );
        assert_eq!(
            tracker.on_root_pointer_cancel(3, PointerKind::Touch, false),
            None
        );
    }

    #[test]
    fn hosted_child_pointer_stream_is_ignored() {
        let mut tracker = WebPointerTracker::default();
        assert_eq!(
            tracker.on_root_pointer_down(
                1,
                PointerKind::Mouse,
                40.0,
                40.0,
                PointerButton::Primary,
                false,
                true
            ),
            None
        );
        assert!(
            tracker
                .on_root_pointer_move(1, PointerKind::Mouse, 45.0, 45.0, 1, false)
                .is_empty()
        );
        assert_eq!(
            tracker.on_root_pointer_up(
                1,
                PointerKind::Mouse,
                45.0,
                45.0,
                PointerButton::Primary,
                false
            ),
            None
        );
        assert_eq!(
            tracker.on_window_pointer_up(1, PointerKind::Mouse, 45.0, 45.0, PointerButton::Primary),
            None
        );
    }
}
