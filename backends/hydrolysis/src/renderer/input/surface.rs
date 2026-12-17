//! Generic embedded-surface input routing.
//!
//! An embedded surface is a rectangle of the window that draws its own
//! interactive content and therefore owns the input landing on it: a browser
//! engine, any [`GpuContentLeaf`](waterui_graphics::backend::GpuContentLeaf) or
//! [`ExternalFrameView`](waterui_graphics::ExternalFrameView) whose leaf asks
//! for input with
//! [`wants_input_events`](waterui_graphics::backend::GpuContentLeaf::wants_input_events),
//! or any [`Canvas`](waterui_graphics::canvas::Canvas) whose mounted
//! [`CanvasView`](waterui_graphics::backend::CanvasView) asks the same through
//! [`CanvasView::wants_input_events`](waterui_graphics::backend::CanvasView::wants_input_events).
//!
//! There is one target list, one hit-test arbitration and one focus/capture
//! state machine for both, reached through [`EmbeddedInputSink`], and one
//! vocabulary at the far end of it: every sink translates into the
//! backend-neutral
//! [`SurfaceInputEvent`](waterui_graphics::input::SurfaceInputEvent). The
//! browser engines are ordinary GPU surfaces now — the CEF and WPE crates own
//! their own input ABIs — so the renderer knows nothing about any of them.

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
#[cfg(hydrolysis_gpu)]
use crate::gpu_view::{ExternalFrameRuntime, GpuContentRuntime};
use core::future::Future;
use core::num::NonZeroU32;
use core::pin::Pin;
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
use std::collections::VecDeque;
use waterui_graphics::input::{Code, Key, NamedKey, ScrollPhase, ScrollUnit};
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
use waterui_graphics::input::{SurfaceInputEvent, SurfacePointerButton};

#[cfg_attr(
    target_arch = "wasm32",
    expect(
        clippy::future_not_send,
        reason = "wasm32 is single-threaded; the browser Clipboard handle is a JS object and `!Send` by design"
    )
)]
pub async fn read_clipboard_text_async() -> Option<String> {
    let clipboard = match Clipboard::new() {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                target: "waterui::hydrolysis::input",
                error = %error,
                "failed to initialize clipboard for paste"
            );
            return None;
        }
    };
    match clipboard.text().await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                target: "waterui::hydrolysis::input",
                error = %error,
                "failed to read clipboard text"
            );
            None
        }
    }
}

/// Where a surface paste reads the clipboard's text from. The renderer reads
/// the system clipboard through [`read_clipboard_text_async`], the one reader
/// the text fields' paste uses too; a test replaces it with a controllable one
/// ([`SemanticCore::set_clipboard_read`]).
pub type ClipboardRead = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>>>>>;

/// The system clipboard reader every window starts with.
pub fn system_clipboard_read() -> ClipboardRead {
    Rc::new(|| Box::pin(read_clipboard_text_async()))
}

/// One key transition, in the W3C UI Events vocabulary.
pub struct KeyDelivery<'a> {
    pub(crate) pressed: bool,
    pub(crate) logical: &'a Key,
    pub(crate) code: Code,
    #[cfg_attr(
        not(any(trybuild, hydrolysis_canvas, hydrolysis_gpu)),
        expect(
            dead_code,
            reason = "only SurfaceInputSink forwards key repeat to embedded surfaces"
        )
    )]
    pub(crate) repeat: bool,
    pub modifiers: Modifiers,
}

/// Backend-owned input sink for one embedded surface.
///
/// Positions are logical and surface-local: the surface's own top-left is
/// `(0, 0)`.
pub trait EmbeddedInputSink {
    /// A pointer that identifies the *owner* of this sink, stable across
    /// frames.
    ///
    /// Targets are re-emitted from scratch every frame, so the sink object a
    /// frame registers is not the one the previous frame registered. Focus and
    /// pointer capture are held across frames and must therefore compare
    /// owners, never sink allocations — comparing the latter retires focus on
    /// the very next frame and silently swallows every keystroke after the
    /// first.
    fn identity(&self) -> *const ();
    fn set_focus(&self, focused: bool);
    fn set_modifiers(&self, modifiers: Modifiers);
    fn pointer_move(&self, position: kurbo::Point);
    /// A button transition; `click_count` is the press's place in its
    /// multi-click run, and a release carries the count of the press it ends.
    fn pointer_button(
        &self,
        pressed: bool,
        button: PointerButton,
        position: kurbo::Point,
        click_count: NonZeroU32,
    );
    fn scroll(
        &self,
        position: kurbo::Point,
        delta_x: f32,
        delta_y: f32,
        unit: ScrollUnit,
        phase: ScrollPhase,
    );
    fn key(&self, delivery: &KeyDelivery<'_>);
    /// The platform's paste command: reads the clipboard through `clipboard`
    /// and delivers its text as a paste, once the read completes. Whatever
    /// reaches the sink meanwhile waits behind it, so the surface sees its
    /// events in the order the platform produced them.
    fn paste(&self, clipboard: &ClipboardRead);
    fn text_input(&self, text: &str);
    fn composition_start(&self);
    fn composition_update(&self, text: &str, caret: Option<usize>);
    fn composition_commit(&self, text: &str);
    fn composition_cancel(&self);
    /// The surface's own text caret, in logical surface-local coordinates, for
    /// placing the platform's input-method candidate window.
    fn ime_caret(&self) -> Option<kurbo::Rect>;
    /// The surface's requested pointer cursor style while hovered, if any.
    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        None
    }
}

pub struct EmbeddedInputTarget<E: crate::text::TextEngine> {
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    /// The owner chain the registration ran under — innermost last, matching
    /// `PointerTarget::owners` for gesture hit-test occlusion.
    pub(crate) owners: Vec<RetainedIdentity>,
    /// The surface owner's interaction identity — what keyboard focus and a
    /// `.focused(binding)` write address the surface by.
    pub(crate) interaction_key: InteractionKey,
    pub(crate) local_bounds: kurbo::Rect,
    /// The paint clip enclosing the surface when it flushed, in window
    /// hit-test space — a surface straddling a scroll viewport only takes
    /// input where it is painted (water-rs/hydrolysis#252).
    pub(crate) hit_clip: Option<kurbo::Rect>,
    pub(crate) inverse_transform: kurbo::Affine,
    pub(crate) depth: usize,
    pub(crate) order: usize,
    pub(crate) modal: bool,
    pub(crate) sink: Rc<dyn EmbeddedInputSink>,
    /// The `OnKeyPress` scopes enclosing the view this target was registered
    /// from, innermost first — the chain an unconsumed key bubbles through
    /// while this surface holds keyboard focus.
    pub(crate) key_handlers: Option<Rc<KeyHandlerNode>>,
    /// Written by `.focused(binding)` when it wraps this surface.
    pub(crate) focus_binding: Option<Binding<bool>>,
    /// The node the surface emits for the semantic tree. Keyboard traversal
    /// reaches the surface through it, and an assistive `Focus` request on it
    /// resolves back to the surface's interaction identity.
    #[cfg(feature = "accessibility")]
    pub(crate) accessibility_node_id: Option<AccessibilityNodeId>,
}

impl<E: crate::text::TextEngine> EmbeddedInputTarget<E> {
    pub(crate) fn local_position(&self, point: kurbo::Point) -> Option<kurbo::Point> {
        if self.hit_clip.is_some_and(|clip| !clip.contains(point)) {
            return None;
        }
        self.local_bounds
            .contains(self.inverse_transform * point)
            .then(|| self.local_position_unclamped(point))
    }

    /// The surface-local position of a window point, whether or not it is
    /// inside the surface. Used while this target holds the pointer capture, a
    /// drag that has left the surface still being the surface's drag.
    pub(crate) fn local_position_unclamped(&self, point: kurbo::Point) -> kurbo::Point {
        let local = self.inverse_transform * point;
        kurbo::Point::new(
            local.x - self.local_bounds.x0,
            local.y - self.local_bounds.y0,
        )
    }

    /// Maps a surface-local rect back into window hit-test space.
    pub(crate) fn to_window_rect(&self, local: kurbo::Rect) -> kurbo::Rect {
        self.inverse_transform.inverse().transform_rect_bbox(
            local + kurbo::Vec2::new(self.local_bounds.x0, self.local_bounds.y0),
        )
    }
}

/// An embedded surface that took a bubbled key press — the matching release
/// belongs to it, not to whichever sink holds keyboard focus.
pub struct BubbledKeySink {
    pub(crate) logical: Key,
    pub(crate) code: Code,
    pub(crate) modifiers: Modifiers,
    pub(crate) sink: Rc<dyn EmbeddedInputSink>,
}

/// Something that consumes the neutral [`SurfaceInputEvent`] vocabulary: the
/// runtime of an embedded [`GpuView`](waterui_graphics::GpuView) or a
/// self-drawn [`Canvas`](waterui_graphics::canvas::Canvas).
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
pub trait SurfaceInputReceiver {
    fn input(&mut self, event: &SurfaceInputEvent);
    /// The receiver's text caret, in logical surface-local coordinates.
    fn ime_caret(&self) -> Option<kurbo::Rect>;
    /// The receiver's requested pointer cursor style while hovered, if any.
    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        None
    }
}

#[cfg(hydrolysis_gpu)]
impl SurfaceInputReceiver for GpuContentRuntime {
    fn input(&mut self, event: &SurfaceInputEvent) {
        let _ = self.view.input(event);
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        self.view.ime_caret()
    }

    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.view.cursor_style()
    }
}

#[cfg(hydrolysis_gpu)]
impl SurfaceInputReceiver for ExternalFrameRuntime {
    fn input(&mut self, event: &SurfaceInputEvent) {
        let _ = self.view.input(event);
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        self.view.ime_caret()
    }

    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.view.cursor_style()
    }
}

/// A `Canvas` redraws through the invalidator or signal bindings it holds,
/// so delivering an event requests no frame here directly.
#[cfg(hydrolysis_canvas)]
impl SurfaceInputReceiver for crate::renderer::tree::CanvasRuntime {
    fn input(&mut self, event: &SurfaceInputEvent) {
        let _ = self.view.input(event);
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        self.view.ime_caret()
    }

    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.view.cursor_style()
    }
}

/// Bridges a [`SurfaceInputReceiver`] to the renderer's embedded input routing.
///
/// Constructed fresh on every registration; [`Self::identity`] reports the
/// receiver it drives, which outlives the frame.
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
pub struct SurfaceInputSink<R> {
    receiver: Rc<RefCell<R>>,
    /// The receiver's paste queue — shared by every sink registered for it,
    /// so a paste started through one frame's sink orders the events of the
    /// next frame's.
    pastes: Rc<RefCell<PasteQueue>>,
}

/// What a surface's input waits behind: the pastes whose clipboard read is
/// still pending, and every event that reached the surface after the oldest
/// of them.
///
/// The queue is the surface's input in platform order. An empty queue means
/// nothing waits, and events are delivered at once.
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
#[derive(Debug, Default)]
pub struct PasteQueue {
    slots: VecDeque<PasteSlot>,
    next_ticket: u64,
}

#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
#[derive(Debug)]
enum PasteSlot {
    /// A paste whose clipboard read has not finished, by ticket.
    Reading(u64),
    /// An event that arrived behind a pending paste, or a finished paste.
    Ready(SurfaceInputEvent),
}

#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
impl PasteQueue {
    /// Whether an event must wait rather than be delivered at once.
    fn is_holding(&self) -> bool {
        !self.slots.is_empty()
    }

    /// Opens a slot for a paste whose read starts now.
    fn begin(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.slots.push_back(PasteSlot::Reading(ticket));
        ticket
    }

    /// Takes the next event off the front of the queue, when no unfinished
    /// paste is in front of it.
    fn next_ready(&mut self) -> Option<SurfaceInputEvent> {
        if !matches!(self.slots.front(), Some(PasteSlot::Ready(_))) {
            return None;
        }
        match self.slots.pop_front() {
            Some(PasteSlot::Ready(event)) => Some(event),
            _ => unreachable!("the front slot was just matched as an event"),
        }
    }

    /// Resolves the paste `ticket` with the clipboard's text: a paste of text
    /// takes its place in the queue, and a clipboard with none leaves it.
    fn resolve(&mut self, ticket: u64, text: Option<String>) {
        let index = self
            .slots
            .iter()
            .position(|slot| matches!(slot, PasteSlot::Reading(open) if *open == ticket))
            .expect("a paste resolves exactly once, from its own ticket");
        match text.filter(|text| !text.is_empty()) {
            Some(text) => {
                self.slots[index] = PasteSlot::Ready(SurfaceInputEvent::Paste(text.into()));
            }
            None => {
                self.slots.remove(index);
            }
        }
    }
}

#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
impl<R: SurfaceInputReceiver> SurfaceInputSink<R> {
    pub(crate) const fn new(receiver: Rc<RefCell<R>>, pastes: Rc<RefCell<PasteQueue>>) -> Self {
        Self { receiver, pastes }
    }

    /// Delivers `event` now, or queues it behind a pending paste.
    fn send(&self, event: &SurfaceInputEvent) {
        if self.pastes.borrow().is_holding() {
            self.pastes
                .borrow_mut()
                .slots
                .push_back(PasteSlot::Ready(event.clone()));
            return;
        }
        self.receiver.borrow_mut().input(event);
    }

    /// Delivers every event that is no longer behind an unfinished paste. The
    /// queue is not borrowed while the receiver runs: a handler may send the
    /// surface more input.
    fn drain(receiver: &RefCell<R>, pastes: &RefCell<PasteQueue>) {
        loop {
            let next = pastes.borrow_mut().next_ready();
            let Some(event) = next else {
                return;
            };
            receiver.borrow_mut().input(&event);
        }
    }
}

/// The W3C UI Events button vocabulary has no room for a platform's extra
/// buttons, so an unmapped button is dropped rather than reported as one the
/// view would act on.
#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
const fn surface_pointer_button(button: PointerButton) -> Option<SurfacePointerButton> {
    match button {
        PointerButton::Primary => Some(SurfacePointerButton::Primary),
        PointerButton::Secondary => Some(SurfacePointerButton::Secondary),
        PointerButton::Middle => Some(SurfacePointerButton::Middle),
        PointerButton::Back => Some(SurfacePointerButton::Back),
        PointerButton::Forward => Some(SurfacePointerButton::Forward),
        PointerButton::Other(_) => None,
    }
}

#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
impl<R: SurfaceInputReceiver + 'static> EmbeddedInputSink for SurfaceInputSink<R> {
    fn identity(&self) -> *const () {
        Rc::as_ptr(&self.receiver).cast()
    }

    fn set_focus(&self, focused: bool) {
        self.send(&SurfaceInputEvent::Focus(focused));
    }

    fn set_modifiers(&self, modifiers: Modifiers) {
        self.send(&SurfaceInputEvent::Modifiers(modifiers.into()));
    }

    fn pointer_move(&self, position: kurbo::Point) {
        self.send(&SurfaceInputEvent::PointerMove { position });
    }

    fn pointer_button(
        &self,
        pressed: bool,
        button: PointerButton,
        position: kurbo::Point,
        click_count: NonZeroU32,
    ) {
        let Some(button) = surface_pointer_button(button) else {
            tracing::trace!(
                target: "waterui::hydrolysis::input",
                button = ?button,
                "dropped a pointer button with no W3C meaning for an embedded surface"
            );
            return;
        };
        self.send(&SurfaceInputEvent::PointerButton {
            pressed,
            button,
            position,
            click_count,
        });
    }

    fn scroll(
        &self,
        position: kurbo::Point,
        delta_x: f32,
        delta_y: f32,
        unit: ScrollUnit,
        phase: ScrollPhase,
    ) {
        self.send(&SurfaceInputEvent::Scroll {
            position,
            // winit is positive right/down; SurfaceInputEvent uses the W3C WheelEvent sign.
            delta_x: -f64::from(delta_x),
            delta_y: -f64::from(delta_y),
            unit,
            phase,
        });
    }

    fn paste(&self, clipboard: &ClipboardRead) {
        let ticket = self.pastes.borrow_mut().begin();
        let read = clipboard();
        let receiver = Rc::clone(&self.receiver);
        let pastes = Rc::clone(&self.pastes);
        spawn_local(async move {
            let text = read.await;
            pastes.borrow_mut().resolve(ticket, text);
            Self::drain(&receiver, &pastes);
        })
        .detach();
    }

    fn key(&self, delivery: &KeyDelivery<'_>) {
        self.send(&SurfaceInputEvent::Key {
            pressed: delivery.pressed,
            key: delivery.logical.clone(),
            code: delivery.code,
            modifiers: delivery.modifiers.into(),
            repeat: delivery.repeat,
        });
    }

    fn text_input(&self, text: &str) {
        self.send(&SurfaceInputEvent::TextInput(text.to_owned().into()));
    }

    fn composition_start(&self) {
        self.send(&SurfaceInputEvent::CompositionStart);
    }

    fn composition_update(&self, text: &str, caret: Option<usize>) {
        self.send(&SurfaceInputEvent::CompositionUpdate {
            text: text.to_owned().into(),
            caret,
        });
    }

    fn composition_commit(&self, text: &str) {
        self.send(&SurfaceInputEvent::CompositionCommit(
            text.to_owned().into(),
        ));
    }

    fn composition_cancel(&self) {
        self.send(&SurfaceInputEvent::CompositionCancel);
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        self.receiver.borrow().ime_caret()
    }

    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.receiver.borrow().cursor_style()
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Registers an embedded input target at a laid-out surface's bounds.
    ///
    /// The retained record resolves `local_bounds` through the registering
    /// node's placement chain: the projection back through its inverse is
    /// exactly the logical surface-local position the sink is contracted to
    /// receive, with no display-scale division anywhere on the path.
    ///
    /// `interaction_key` is the surface owner's interaction identity — what
    /// keyboard focus and a `.focused(binding)` write address the surface by.
    /// `accessibility_node_id` is the surface's semantic node, when the
    /// semantic tree exists.
    #[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
    pub(crate) fn register_embedded_input_target(
        &mut self,
        local_bounds: kurbo::Rect,
        sink: Rc<dyn EmbeddedInputSink>,
        interaction_key: InteractionKey,
        modal: bool,
        #[cfg(feature = "accessibility")] accessibility_node_id: Option<AccessibilityNodeId>,
    ) {
        let key_handlers = self.snapshot_key_handlers();
        self.register_retained(
            EmbeddedInputTarget {
                owner: std::rc::Weak::new(),
                owners: self.owner_stack.clone(),
                interaction_key,
                local_bounds,
                hit_clip: None,
                inverse_transform: kurbo::Affine::IDENTITY,
                depth: self.render_depth,
                order: 0,
                modal,
                sink,
                key_handlers,
                focus_binding: None,
                #[cfg(feature = "accessibility")]
                accessibility_node_id,
            },
            local_bounds,
            |regs| &mut regs.embedded_input_targets,
        );
    }

    /// Registers a surface whose drawing asked for input: an embedded
    /// [`GpuView`](waterui_graphics::GpuView) runtime or a
    /// [`Canvas`](waterui_graphics::canvas::Canvas) runtime.
    ///
    /// `focus_node` is the surface's semantic node, when the semantic tree
    /// exists.
    #[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
    pub(crate) fn register_surface_input_target<R: SurfaceInputReceiver + 'static>(
        &mut self,
        local_bounds: kurbo::Rect,
        env: &Environment,
        receiver: Rc<RefCell<R>>,
        #[cfg(feature = "accessibility")] focus_node: Option<AccessibilityNodeId>,
    ) {
        let modal = env
            .get::<crate::theme::ModalInteraction>()
            .is_some_and(crate::theme::ModalInteraction::is_active);
        if modal {
            self.register_modal_scope(env);
        }
        let interaction_key = InteractionKey::for_rc(&receiver, 0);
        let pastes = self.hit_test.paste_queue_of(Rc::as_ptr(&receiver).cast());
        self.register_embedded_input_target(
            local_bounds,
            Rc::new(SurfaceInputSink::new(receiver, pastes)),
            interaction_key,
            modal,
            #[cfg(feature = "accessibility")]
            focus_node,
        );
    }

    /// Whether `target` is reachable under the current modal shield.
    ///
    /// While a modal shield is active, surfaces outside the modal layer are
    /// inert. A `.dialog` stacks above any `.sheet` and carries only dialog
    /// controls, so no embedded surface belongs to the frontmost layer while
    /// a dialog is open.
    pub(crate) fn embedded_target_is_modal_live(&self, target: &EmbeddedInputTarget<E>) -> bool {
        if !self.modal_shield_active() {
            return true;
        }
        #[cfg(waterui_feature = "dialog")]
        if self.popup_menu.dialog_stack.front().is_some() {
            return false;
        }
        target.modal
    }

    fn active_focused_embedded_sink(&self) -> Option<Rc<dyn EmbeddedInputSink>> {
        let sink = self.hit_test.focused_embedded_sink.as_ref()?;
        if self.modal_shield_active() {
            let modal_live = self.hit_test.embedded_input_targets.iter().any(|target| {
                target.sink.identity() == sink.identity()
                    && self.embedded_target_is_modal_live(target)
            });
            if !modal_live {
                return None;
            }
        }
        Some(Rc::clone(sink))
    }

    /// The focused embedded sink allowed to receive input right now, after
    /// materializing the latest modal-shield state.
    pub(crate) fn focused_embedded_sink_for_input(&mut self) -> Option<Rc<dyn EmbeddedInputSink>> {
        self.registries();
        self.active_focused_embedded_sink()
    }

    pub(super) fn topmost_embedded_target_at(
        &self,
        point: kurbo::Point,
    ) -> Option<(usize, kurbo::Point)> {
        self.hit_test
            .embedded_input_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| self.embedded_target_is_modal_live(target))
            .filter_map(|(index, target)| {
                target
                    .local_position(point)
                    .map(|position| (index, position))
            })
            .max_by(|(left, _), (right, _)| {
                let left_target = &self.hit_test.embedded_input_targets[*left];
                let right_target = &self.hit_test.embedded_input_targets[*right];
                Self::target_hit_priority(left_target.depth, left_target.order, *left).cmp(
                    &Self::target_hit_priority(right_target.depth, right_target.order, *right),
                )
            })
    }

    pub(super) fn embedded_target_wins_at(
        &self,
        point: kurbo::Point,
        pointer_priority: Option<(usize, usize, usize)>,
        text_priority: Option<(usize, usize, usize)>,
    ) -> Option<(usize, EmbeddedInputTarget<E>, kurbo::Point)> {
        let (index, position) = self.topmost_embedded_target_at(point)?;
        let target = &self.hit_test.embedded_input_targets[index];
        let embedded_priority = Self::target_hit_priority(target.depth, target.order, index);
        if pointer_priority.is_some_and(|priority| priority > embedded_priority)
            || text_priority.is_some_and(|priority| priority > embedded_priority)
            || self.occluded_by_gesture_region(point, target.order, &target.owners)
        {
            return None;
        }
        Some((index, target.clone(), position))
    }

    pub(crate) fn handle_embedded_pointer_move(&mut self, point: kurbo::Point) -> bool {
        self.registries();
        if let Some(target) = self.hit_test.active_embedded_target.as_ref() {
            if !self.embedded_target_is_modal_live(target) {
                self.hit_test.active_embedded_target = None;
                return false;
            }
            target
                .sink
                .pointer_move(target.local_position_unclamped(point));
            return true;
        }
        // Pointer-capture semantics: a press that landed on a gesture
        // recognizer, a `captures_drag` target, or a text-selection drag owns
        // the sequence until release — surfaces it crosses see none of its
        // moves. A surface that took the press itself keeps its own capture
        // through `active_embedded_target` above.
        if self.gesture_engine.has_active_recognizer()
            || self.hit_test.active_pointer_drag_target.is_some()
        {
            return false;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        if self.text_editing.selection_drag_index().is_some() {
            return false;
        }
        let pointer_priority = self
            .hit_test
            .pointer_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.bounds.contains(point))
            .map(|(index, target)| Self::target_hit_priority(target.depth, target.order, index))
            .max();
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        let text_priority = self.topmost_text_input_index_at_point(point).map(|index| {
            let target = &self.text_editing.text_input_targets[index];
            Self::target_hit_priority(target.depth, target.order, index)
        });
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        let text_priority = None;
        let Some((_, target, position)) =
            self.embedded_target_wins_at(point, pointer_priority, text_priority)
        else {
            return false;
        };
        target.sink.pointer_move(position);
        true
    }

    /// Delivers the release of a key whose press bubbled into an embedded
    /// surface back to that same surface — the focused sink never saw the
    /// press, so it must not see the release either.
    pub(crate) fn handle_bubbled_key_release(&mut self, delivery: &KeyDelivery<'_>) -> bool {
        if delivery.pressed {
            return false;
        }
        let Some(index) =
            self.hit_test.bubbled_key_sinks.iter().position(|entry| {
                entry.code == delivery.code && entry.logical == *delivery.logical
            })
        else {
            return false;
        };
        self.hit_test.bubbled_key_sinks[index].sink.key(delivery);
        self.hit_test.bubbled_key_sinks.remove(index);
        true
    }

    pub(crate) fn handle_embedded_key(&mut self, delivery: &KeyDelivery<'_>) -> bool {
        // GTK's text-view convention: while a surface holds keyboard focus,
        // Tab and Shift-Tab are surface input like any other key — a
        // terminal needs them for completion and backtab. Ctrl+Tab and
        // Ctrl+Shift+Tab are the way out: the surface never sees them, the
        // traversal gate takes them, and the move sends the surface its
        // `Focus(false)` exactly as it does for any other focused control.
        if matches!(delivery.logical, Key::Named(NamedKey::Tab)) && delivery.modifiers.control {
            return false;
        }
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        sink.key(delivery);
        true
    }

    pub(crate) fn handle_embedded_text_input(&mut self, text: &str) -> bool {
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        sink.text_input(text);
        true
    }

    /// Drives the composition state machine for the focused surface.
    ///
    /// The platform reports pre-edit text; the W3C session (`start` → `update`
    /// … → `commit`/`cancel`) is derived here, once, so no sink has to infer
    /// it. An empty pre-edit while composing is the platform abandoning the
    /// session.
    pub(crate) fn handle_embedded_ime_preedit(&mut self, text: &str, caret: Option<usize>) -> bool {
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        if text.is_empty() {
            if self.hit_test.embedded_composing {
                self.hit_test.embedded_composing = false;
                sink.composition_cancel();
            }
            return true;
        }
        if !self.hit_test.embedded_composing {
            self.hit_test.embedded_composing = true;
            sink.composition_start();
        }
        sink.composition_update(text, caret);
        true
    }

    pub(crate) fn handle_embedded_ime_commit(&mut self, text: &str) -> bool {
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        // A platform may commit without ever having sent a pre-edit (a dead
        // key resolving, a candidate picked from a palette). That is still a
        // composition as far as the surface is concerned, so open the session
        // rather than passing the text off as a plain insertion.
        if !self.hit_test.embedded_composing {
            sink.composition_start();
        }
        self.hit_test.embedded_composing = false;
        sink.composition_commit(text);
        true
    }

    pub(crate) fn handle_embedded_ime_disabled(&mut self) -> bool {
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        if !self.hit_test.embedded_composing {
            return false;
        }
        self.hit_test.embedded_composing = false;
        sink.composition_cancel();
        true
    }

    pub(crate) fn update_embedded_modifiers(&mut self, modifiers: Modifiers) {
        self.hit_test.modifiers = modifiers;
        if let Some(sink) = self.focused_embedded_sink_for_input() {
            sink.set_modifiers(modifiers);
        }
    }

    /// The window itself gained or lost focus.
    ///
    /// Blur is not a focus move: the sink holding keyboard focus keeps it —
    /// as platforms keep the focused element of an inactive window — and is
    /// only told focus left (`Focus(false)`), hearing it return
    /// (`Focus(true)`) on the refocus, which is what a terminal's focus
    /// reporting (DECSET 1004) needs. Element-focus moves made while the
    /// window is blurred emit no Focus events at all — both surfaces stay
    /// unfocused as far as focus reporting is concerned — so the holder
    /// hears a single `Focus(true)` on the refocus.
    pub(crate) fn handle_window_focused(&mut self, focused: bool) -> bool {
        if self.hit_test.window_blurred != focused {
            return false;
        }
        self.hit_test.window_blurred = !focused;
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        sink.set_focus(focused);
        true
    }

    /// The embedded-input target registered for the surface owner behind
    /// `key`, if the surface is still mounted.
    pub(crate) fn embedded_index_for_key(&self, key: &InteractionKey) -> Option<usize> {
        self.hit_test
            .embedded_input_targets
            .iter()
            .position(|target| &target.interaction_key == key)
    }

    /// The embedded-input target behind the semantic node the surface
    /// emitted, when the tree walks it.
    #[cfg(feature = "accessibility")]
    pub(crate) fn embedded_index_for_node(&self, node: AccessibilityNodeId) -> Option<usize> {
        self.hit_test
            .embedded_input_targets
            .iter()
            .position(|target| target.accessibility_node_id == Some(node))
    }

    /// Whether the surface owner behind `key` holds embedded focus.
    pub(crate) fn is_focused_embedded(&self, key: &InteractionKey) -> bool {
        self.hit_test.focused_embedded_key.as_ref() == Some(key)
    }

    /// Moves embedded focus to the surface owner `key` names — the
    /// programmatic half of the shared focus model, reached by
    /// `.focused(binding)` writes and the keyboard traversal alike.
    ///
    /// Taking focus: the surface takes semantic focus with it, its sink
    /// receives `Focus(true)`, and editing on any text field ends — the same
    /// rule a pointer press on the surface follows. Releasing it drops
    /// semantic focus only while it still rests on that surface, then sends
    /// `Focus(false)`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
    )]
    pub(crate) fn set_focused_embedded_key(&mut self, focused: Option<InteractionKey>) -> bool {
        // See `set_focused_text_input_key`: mid-flush focus moves resolve
        // against registered machinery, not last frame's staged lists.
        self.registries();
        let previous = self.hit_test.focused_embedded_key.clone();
        if previous == focused {
            return false;
        }
        let index = focused
            .as_ref()
            .and_then(|key| self.embedded_index_for_key(key));
        let mut changed = false;
        if let Some(key) = focused.as_ref() {
            #[cfg(feature = "accessibility")]
            let node = self.focus_node_for_key(key);
            changed |= self.set_keyboard_focus_impl(
                Some(key.clone()),
                #[cfg(feature = "accessibility")]
                node,
                self.hit_test.keyboard_focus_visible,
            );
            changed |= self.hit_test.set_embedded_focus_index(index);
            // Landing on a surface ends text editing exactly as a
            // pointer press on one does (#95's rule).
            #[cfg(any(feature = "text-field", feature = "secure-field"))]
            {
                changed |= self.set_focused_text_input(None);
            }
        } else {
            if self.hit_test.keyboard_focus == previous {
                changed |= self.set_keyboard_focus_impl(
                    None,
                    #[cfg(feature = "accessibility")]
                    None,
                    false,
                );
            }
            changed |= self.hit_test.set_embedded_focus_index(None);
        }
        changed
    }

    /// The focused embedded surface's caret, in window hit-test space.
    ///
    /// The surface reports it in its own logical coordinates; its live target
    /// supplies the transform, so a surface that has moved since it was
    /// focused still places the candidate window correctly.
    pub(crate) fn focused_embedded_ime_caret(&self) -> Option<kurbo::Rect> {
        self.focused_embedded_ime_target().map(|(_, rect)| rect)
    }

    /// The focused embedded surface's stable sink identity and caret rectangle
    /// in window hit-test space.
    pub(crate) fn focused_embedded_ime_target(&self) -> Option<(usize, kurbo::Rect)> {
        let sink = self.active_focused_embedded_sink()?;
        let caret = sink.ime_caret()?;
        let target = self.hit_test.embedded_input_targets.iter().find(|target| {
            target.sink.identity() == sink.identity() && self.embedded_target_is_modal_live(target)
        })?;
        Some((
            target.sink.identity() as usize,
            target.to_window_rect(caret),
        ))
    }
}

impl<E: crate::text::TextEngine> Clone for EmbeddedInputTarget<E> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            owners: self.owners.clone(),
            interaction_key: self.interaction_key.clone(),
            local_bounds: self.local_bounds,
            hit_clip: self.hit_clip,
            inverse_transform: self.inverse_transform,
            depth: self.depth,
            order: self.order,
            modal: self.modal,
            sink: self.sink.clone(),
            key_handlers: self.key_handlers.clone(),
            focus_binding: self.focus_binding.clone(),
            #[cfg(feature = "accessibility")]
            accessibility_node_id: self.accessibility_node_id,
        }
    }
}

#[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
impl<E: crate::text::TextEngine> HitTestState<E> {
    /// The paste queue of the surface whose receiver is `identity`, created
    /// on first use. Queues of surfaces no sink or pending paste holds any
    /// more are dropped.
    pub(crate) fn paste_queue_of(&mut self, identity: *const ()) -> Rc<RefCell<PasteQueue>> {
        if let Some(queue) = self.paste_queues.get(&identity).and_then(Weak::upgrade) {
            return queue;
        }
        self.paste_queues
            .retain(|_, queue| queue.strong_count() > 0);
        let queue = Rc::new(RefCell::new(PasteQueue::default()));
        self.paste_queues.insert(identity, Rc::downgrade(&queue));
        queue
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Delivers the platform's paste command, carrying `text`, to the
    /// content holding keyboard focus: the focused surface hears it as
    /// [`SurfaceInputEvent::Paste`], in order with the pastes its shortcut
    /// started, and a focused text input has its selection replaced.
    ///
    /// Returns whether focused content took the paste.
    pub(crate) fn paste_text(&mut self, text: &str) -> bool {
        if let Some(sink) = self.focused_embedded_sink_for_input() {
            let text = text.to_owned();
            let carried: ClipboardRead = Rc::new(move || {
                let text = text.clone();
                Box::pin(async move { Some(text) })
            });
            sink.paste(&carried);
            return true;
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        let pasted = self.paste_text_into_focused_target(text);
        #[cfg(not(any(feature = "text-field", feature = "secure-field")))]
        let pasted = false;
        pasted
    }

    /// Handles the platform's paste shortcut for the surface holding
    /// keyboard focus: the press starts a paste of the clipboard's text, the
    /// matching release is consumed with it, and neither reaches the surface
    /// as a key — the shortcut is the paste command.
    ///
    /// Returns whether `delivery` was the shortcut's press or release.
    pub(crate) fn handle_embedded_paste_shortcut(&mut self, delivery: &KeyDelivery<'_>) -> bool {
        if !delivery.pressed {
            let Some(index) = self
                .hit_test
                .paste_shortcut_keys
                .iter()
                .position(|code| *code == delivery.code)
            else {
                return false;
            };
            self.hit_test.paste_shortcut_keys.remove(index);
            return true;
        }
        let Some(sink) = self.focused_embedded_sink_for_input() else {
            return false;
        };
        if !self
            .hit_test
            .input_conventions
            .paste_shortcut
            .matches(delivery.logical, delivery.modifiers)
        {
            return false;
        }
        sink.paste(&self.hit_test.clipboard_read);
        if !self.hit_test.paste_shortcut_keys.contains(&delivery.code) {
            self.hit_test.paste_shortcut_keys.push(delivery.code);
        }
        true
    }

    /// Replaces where surface pastes read the clipboard from, so a test
    /// controls what the clipboard holds and when its read finishes.
    #[cfg(all(test, hydrolysis_gpu_painter))]
    pub(crate) fn set_clipboard_read(&mut self, clipboard: ClipboardRead) {
        self.hit_test.clipboard_read = clipboard;
    }
}

/// Remembers the size and scale a surface was last told about, so its
/// [`SurfaceInputEvent::Resize`] is delivered once per change rather than
/// once per frame.
#[cfg(any(hydrolysis_gpu, hydrolysis_canvas))]
#[derive(Debug)]
pub struct ResizeTracker {
    last: Option<(kurbo::Size, f32)>,
}

#[cfg(any(hydrolysis_gpu, hydrolysis_canvas))]
impl ResizeTracker {
    /// A tracker that has told its surface nothing yet.
    pub(crate) const fn new() -> Self {
        Self { last: None }
    }

    /// The [`SurfaceInputEvent::Resize`] a surface of logical `size` at
    /// display `scale` is owed, or `None` when it already has it.
    pub(crate) fn changed(&mut self, size: kurbo::Size, scale: f32) -> Option<SurfaceInputEvent> {
        if self.last == Some((size, scale)) {
            return None;
        }
        self.last = Some((size, scale));
        Some(SurfaceInputEvent::Resize { size, scale })
    }
}
