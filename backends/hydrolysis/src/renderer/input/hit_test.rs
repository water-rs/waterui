use super::edge_stretch::{ScrollStretch, shown_stretch};
// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::num_cast::f64_as_f32;
use crate::platform::Overscroll;
use crate::theme::{InteractionFocusBinding, InteractionMotion, ModalInteraction};
use kurbo::Point;
use nami::Signal as _;
use std::path::PathBuf;
use waterui_backend_core::gesture::GesturePlacement;
#[cfg(feature = "menu")]
use waterui_backend_core::gesture::LONG_PRESS_SLOP;
use waterui_core::contract_violation;
use waterui_graphics::input::{Code, GesturePhase, ScrollPhase, ScrollUnit};
use waterui_interaction::drag_drop::{DragPayload, DropInfo, Files};
use waterui_interaction::gesture::PointerButton as WuiPointerButton;
use waterui_interaction::interaction::{InteractionReport, InteractionState, Selected};
use waterui_layout::scroll::Axis as ScrollAxis;
use waterui_url::Url;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DropTargetKey {
    depth: usize,
    order: usize,
}

pub struct DropTarget<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    pub(crate) key: DropTargetKey,
    pub(crate) env: Environment,
    pub(crate) destination: Rc<RefCell<DropDestination>>,
}

/// A shareable drop destination. The [`DropDestination`] is wrapped in
/// `Rc<RefCell<…>>` once (the form the hit-test stores), so a retained
/// `Wrapper` node can hold it by value and re-register the same handle on
/// every flush.
#[derive(Clone)]
pub struct DropDestinationHandles {
    destination: Rc<RefCell<DropDestination>>,
}

impl DropDestinationHandles {
    pub(crate) fn from_destination(destination: DropDestination) -> Self {
        Self {
            destination: Rc::new(RefCell::new(destination)),
        }
    }
}

pub struct ActiveDrag {
    pub(crate) payload: DragPayload,
    pub(crate) hovered_target: Option<DropTargetKey>,
}

/// An in-flight OS file drag. The path list lives here rather than in the
/// event batch: winit reports the files of a drag one `HoveredFile` /
/// `DroppedFile` event at a time, and nothing guarantees they all arrive in
/// one batch, so the list must survive the lifetime of the drag — from the
/// first `HoveredFile` until the drop is delivered or the hover cancelled.
pub struct OsFileDrag {
    /// Every path winit has reported for this drag.
    pub(crate) paths: Vec<PathBuf>,
    /// Where the drag is in its lifetime — see [`OsFileDragPhase`].
    pub(crate) phase: OsFileDragPhase,
}

/// How far an [`OsFileDrag`] has progressed. Once a `DroppedFile` arrives the
/// drag can only be `Dropping`, so the impossible "collected a file while not
/// dropping" state is unwritable.
pub enum OsFileDragPhase {
    /// Only `HoveredFile`s have arrived; no drop has begun.
    Hovering,
    /// A `DroppedFile` arrived and the drop is collecting its files.
    /// `collected_this_drain` stays set while the drain that received the
    /// last `DroppedFile` is open; the first drain that closes without
    /// adding one ends the drop and delivers.
    Dropping { collected_this_drain: bool },
}

#[derive(Clone)]
/// A gesture hit region registered this frame, mirrored from the gesture
/// engine's target list: the press path weighs a press candidate against the
/// gesture regions that outrank it, and the engine does not hand its bounds
/// back out.
pub struct GestureRegion {
    /// Hit-test rectangle in window coordinates.
    pub(crate) bounds: kurbo::Rect,
    /// The shared hit-test order taken at registration — comparable to a
    /// pointer target's `order`, so a gesture region registered after a press
    /// outranks it.
    pub(crate) order: usize,
    /// The owner chain the registration ran under — the retained nodes whose
    /// subtrees were flushing, innermost last. The ancestry the press path
    /// reads to tell a gesture registered inside a view from one attached to
    /// the view itself.
    pub(crate) owners: Vec<RetainedIdentity>,
}

pub struct PointerTarget<E: crate::text::TextEngine> {
    pub bounds: kurbo::Rect,
    /// Window space to the space of the bounds the target registered,
    /// resolved when the target stages — where a press lands in the
    /// widget's own space.
    pub(crate) to_local: kurbo::Affine,
    pub(crate) captures_drag: bool,
    pub(crate) action_dirty: Dirty,
    pub(crate) depth: usize,
    pub(crate) order: usize,
    pub(crate) press_slot: Option<PressSlot>,
    /// The owner chain the registration ran under — the retained nodes whose
    /// subtrees were flushing, innermost last. The ancestry the press path
    /// reads to tell a gesture registered inside a view's subtree from one
    /// attached to a disjoint subtree painted above or below it. A gesture
    /// registered inside a strict descendant of the press's owner claims the
    /// press; one attached to the same view coexists; a target whose last
    /// owner is in a gesture region's chain is an ancestor of it and never
    /// occludes it. An empty chain — a press registered outside any retained
    /// node — is never an ancestor and is never claimed.
    pub(crate) owners: Vec<RetainedIdentity>,
    /// The node cell that registered this target — dispatch marks it (not
    /// the root) when press/drag state changes under it.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    /// Replayable state-layer handles for the widget owning this target, so
    /// press feedback animates without a structural rebuild.
    pub(crate) interaction: Option<Rc<InteractionLayerHandles>>,
    pub(crate) action: PointerAction<E>,
    /// The control's own handling of a press on this target, when it tracks
    /// the press instead of acting on release ([`Track`]). The action still
    /// answers keyboard activation.
    pub(crate) track: Option<TrackAction>,
    pub(crate) keyboard_step: Option<KeyboardStepAction>,
    /// Whether a press at a window point inside `bounds` is this target's,
    /// asked as the press lands. A press it declines is not a hit: it
    /// reaches the next target beneath, as if `bounds` did not cover it.
    pub(crate) press_filter: Option<PressFilter>,
    pub(crate) keyboard_focusable: bool,
    pub(crate) modal: bool,
    /// The `OnKeyPress` scopes enclosing the view this target was registered
    /// from, innermost first — the chain an unconsumed key bubbles through
    /// while this target holds keyboard focus.
    pub(crate) key_handlers: Option<Rc<KeyHandlerNode>>,
}

/// Answers whether a press at a window point from a pointer kind belongs to a target.
pub type PressFilter = Rc<dyn Fn(kurbo::Point, PointerKind) -> bool>;

impl<E: crate::text::TextEngine> PointerTarget<E> {
    fn release(&self, renderer: &mut SemanticCore<E>, point: kurbo::Point, env: &Environment) {
        // A release within the slot's cancel distance of the target
        // still activates it.
        let reach = self
            .press_slot
            .as_ref()
            .map_or(0.0, |slot| slot.cancel_distance);
        let within_reach = self.bounds.inflate(reach, reach).contains(point);
        if let Some(track) = self.track.as_ref() {
            (track.borrow_mut())(Track::Release {
                #[cfg(feature = "toggle")]
                point: self.to_local * point,
                within_reach,
            });
        }
        if within_reach && self.track.is_none() {
            // The action's verdict is "the tap landed", not a layout
            // input: whatever it writes marks its own readers through
            // the signal guards, so an ordinary activation marks
            // nothing and counts nothing toward this release's
            // `changed` (water-rs/waterui#2941).
            let _ = (self.action.borrow_mut())(renderer, point, env);
        }
    }

    /// Whether a press at `point` from `pointer_kind` lands on this target.
    fn takes_press_at(&self, point: kurbo::Point, pointer_kind: PointerKind) -> bool {
        self.bounds.contains(point)
            && self
                .press_filter
                .as_ref()
                .is_none_or(|filter| filter(point, pointer_kind))
    }
}

/// An in-flight scrollbar-thumb drag: which scroll slot owns it (the handle's
/// cache key) and where inside the thumb the pointer grabbed it, in hit-space
/// pixels along the scroll axis. Held on [`HitTestState`] rather than in the
/// drag closure so a mid-drag re-registration continues seamlessly.
pub struct ScrollbarDrag<E: crate::text::TextEngine> {
    pub key: usize,
    pub(crate) grab: f64,
    /// The cell that owns the scroll slot the drag widens — attribution
    /// for the ending mark.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
}

#[derive(Clone)]
pub struct PendingPointerPress {
    pub slot: PressSlot,
    pub(crate) origin: kurbo::Point,
    /// The press point in the target's registered space.
    pub(crate) local_origin: kurbo::Point,
    pub(crate) starts_at: Instant,
    /// What the press marks its owner with once it starts
    /// ([`InteractionLayerHandles::repaint`]).
    pub(crate) repaint: Option<Dirty>,
}

/// An armed press-and-hold on a `.context_menu` region — the context-menu
/// gesture the platforms reserve for pointers that carry no secondary
/// button. A touch or pen primary press that stays within
/// [`LONG_PRESS_SLOP`] for [`CONTEXT_MENU_HOLD_DURATION`] opens the
/// region's menu at the press point and consumes the press, so no tap fires
/// on release. The timing shares `LongPressDetector`'s semantics in
/// waterui-backend-core's gesture engine (gesture.rs) — the engine's own
/// slop constant, and the same start-instant-plus-duration deadline; the
/// detector itself is private to that crate.
#[derive(Clone, Copy)]
#[cfg(feature = "menu")]
pub struct PendingContextMenuHold {
    /// The press origin in window hit-test space — the menu anchors there.
    pub(crate) point: kurbo::Point,
    /// The press's start instant in frame time.
    pub(crate) started_at: Instant,
}

/// How long a touch or pen press must hold to earn the gesture — the
/// hold threshold Android, iOS, GTK and Windows all share.
#[cfg(feature = "menu")]
pub const CONTEXT_MENU_HOLD_DURATION: Duration = Duration::from_millis(500);

pub struct CursorTarget<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    pub style: CursorStyle,
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
}

pub struct HoverTarget<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    /// Maps a window hit-test point into the registration's local space —
    /// the inverse of the region's resolved hit transform, rewritten at
    /// materialization like `bounds`. `on_move` receives points through it,
    /// so a handler under any transform reads its own coordinates.
    pub(crate) to_local: kurbo::Affine,
    pub slot: HoverSlot,
    /// Replayable state-layer handles for the widget owning this target, so
    /// hover feedback animates without a structural rebuild.
    pub(crate) handles: Option<Rc<InteractionLayerHandles>>,
    pub(crate) on_enter: Option<HoverAction>,
    pub(crate) on_move: Option<HoverMoveAction>,
    pub(crate) on_exit: Option<HoverAction>,
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
}

/// A region that watches the primary pointer's press without taking part in
/// dispatch: it is told of every press that lands inside its bounds, of the
/// moves of that press and of its end, whichever target claimed the press or
/// whether any did. It is never a candidate for a press, never occludes
/// anything and never captures a drag, so nothing it does changes which
/// target receives an event. The press state lands on `handles`, the
/// widget's interaction handles its look's values follow.
pub struct PointerObserver<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    /// Maps a window hit-test point into the registration's local space,
    /// rewritten at materialization like `bounds`.
    pub(crate) to_local: kurbo::Affine,
    pub(crate) slot: PressSlot,
    pub(crate) handles: Rc<InteractionLayerHandles>,
    /// The node cell that registered the observer.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
}

impl<E: crate::text::TextEngine> Clone for PointerObserver<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            to_local: self.to_local,
            slot: self.slot.clone(),
            handles: Rc::clone(&self.handles),
            owner: self.owner.clone(),
        }
    }
}

pub struct ScrollTarget<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    pub action: ScrollAction,
    /// The scroll view's offset handle, ticked per frame while a smoothed
    /// wheel scroll glides toward its target.
    pub(crate) handle: crate::scroll::ScrollHandle,
    /// The node cell owning this target: a smoothed tick marks it `PAINT`
    /// so the next frame re-records this scroll view's content, nothing
    /// else's. Weak — the target and its owner drop together.
    pub(crate) owner: Weak<crate::renderer::NodeCell<E>>,
    /// The stacking key every target carries: a scroll region painted above
    /// an embedded surface wins the wheel through the same (order, depth)
    /// priority pointer and text targets already sort by.
    pub(crate) depth: usize,
    pub(crate) order: usize,
}

/// A native subview the host platform hit-tests for itself, together with the
/// `WaterUI`-drawn content that has to take clicks away from it.
///
/// A `WKWebView` is an `AppKit` view, so it answers a click before anything
/// Hydrolysis painted over it hears about one: a snackbar, dialog or menu drawn
/// above a web view rendered correctly and was completely inert. Only the
/// renderer knows what it drew on top, so every frame it intersects the
/// interactive targets registered *after* the subview with the subview's own
/// rect and publishes the result through [`Self::sink`]; the platform's view
/// host reads that and refuses those hits.
///
/// Only targets carrying a hit-test order take part — pointer targets, text
/// inputs and other embedded browsers. Scroll and trackpad-pan targets are
/// registered without one, so their position relative to the subview cannot be
/// decided here.
#[derive(Clone)]
pub struct NativeViewOcclusion {
    /// The hosted content's interaction key and runtime: focus requests
    /// for the key move platform focus into it.
    #[cfg(all(hydrolysis_hosted, hydrolysis_gpu))]
    pub(crate) hosted: (InteractionKey, Rc<crate::hosted::HostedRuntime>),
    /// The subview's rect in window hit-test space.
    pub bounds: kurbo::Rect,
    /// The hit-test order the subview was flushed at. Anything registered later
    /// paints above it.
    pub(crate) order: usize,
    /// Shared with the platform's view host. Rects are in window hit-test space.
    #[cfg(all(hydrolysis_hosted, hydrolysis_gpu))]
    pub(crate) sink: crate::hosted::HostedOcclusion,
}

/// Outcome of synchronizing hover targets against a pointer position.
///
/// `visual_changed` means a replayable state layer's target changed (a redraw
/// replays it); `handler_changed` means a user hover handler reported a state
/// change (schedules a retained-tree refresh like any other action).
#[derive(Debug, Default)]
pub struct HoverSync {
    pub(crate) visual_changed: bool,
    pub handler_changed: bool,
    /// Keys whose chrome or handlers actually changed — LAYOUT marks.
    /// `handler_changed` is their non-emptiness plus any action flag.
    pub(crate) chrome_keys: Vec<InteractionKey>,
    /// Keys whose hover only repainted (replayable state layers) — PAINT
    /// marks. Marks touch the changed owners, never every active key.
    pub(crate) paint_keys: Vec<InteractionKey>,
}

pub type PointerAction<E> =
    Rc<RefCell<dyn FnMut(&mut SemanticCore<E>, kurbo::Point, &Environment) -> bool>>;
/// One step of a press a control tracks itself, in the target's local space.
///
/// A control that tracks its press — a switch whose knob follows the
/// pointer — registers a [`TrackAction`] with its pointer target. It sees
/// the press begin, every move, and how the press ends, in place of the
/// target's action running on release: the control decides whether the
/// press was a tap or a drag. The target's action still answers keyboard
/// activation.
#[derive(Debug, Clone, Copy)]
pub enum Track {
    /// The press landed at this point.
    Begin(Point),
    /// The pointer moved to this point at `at`.
    Move(Point, Instant),
    /// The pointer lifted at `point`; `within_reach` says whether that is
    /// within the press slot's cancel distance of the target.
    Release {
        #[cfg(feature = "toggle")]
        point: kurbo::Point,
        within_reach: bool,
    },
    /// Something took the press away: a scroll claimed it, or the pointer
    /// stream was cancelled.
    Cancel,
}

/// A control's handler for [`Track`] steps.
pub type TrackAction = Rc<RefCell<dyn FnMut(Track)>>;
pub type KeyboardStepAction = Rc<RefCell<dyn FnMut(bool) -> bool>>;
pub type HoverAction = Rc<RefCell<dyn FnMut(&Environment) -> bool>>;
/// A hover-move handler; the point is in the registration's local space
/// (the space of the `bounds` it registered), never window space.
pub type HoverMoveAction = Rc<RefCell<dyn FnMut(kurbo::Point, &Environment) -> bool>>;
pub type ScrollAction = Rc<RefCell<dyn FnMut(f32, f32, bool) -> bool>>;

/// How Enter/Space activates a keyboard-focused control — a per-runtime
/// contract, not a feature one.
#[cfg(feature = "accessibility")]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyboardActivation {
    /// Press on key-down and activate on key-up — the rendered contract, with
    /// the pressed affordance held between the two.
    #[default]
    PressRelease,
    /// Dispatch `Click` on key-down — the semantic runtime's contract: with no
    /// presentation there is no pressed affordance to hold.
    Semantic,
}

/// The contract violation a touch press reports when the platform window
/// reported no [`crate::platform::TouchScrollConfig`].
const NO_TOUCH_SCROLL_CONFIG: &str =
    "hydrolysis: a touch press arrived but the platform window reported no touch_scroll_config";

// The flags track independent input facts (composition in flight, window
// blur, an armed press); they are orthogonal bits, not states to sequence,
// so a state-machine refactor would invent transitions that do not exist.
/// A retained window-drag region registered by `.window_drag_region()`.
#[derive(Debug, Clone, Copy)]
pub struct WindowDragRegionTarget {
    pub bounds: kurbo::Rect,
    pub order: usize,
    pub modal: bool,
}

#[allow(clippy::struct_excessive_bools)]
pub struct HitTestState<E: crate::text::TextEngine> {
    /// How many primary presses have landed on an editable target. A
    /// platform with a soft keyboard shows it again when this changes, so a
    /// tap on the field already holding focus brings back a keyboard the
    /// user dismissed.
    activations: u64,
    /// Surfaces that own the input landing on them — embedded browsers and
    /// `GpuSurface`s whose view asked for input. Re-emitted every frame.
    pub(crate) embedded_input_targets: Vec<EmbeddedInputTarget<E>>,
    /// The target holding the pointer capture, kept across frames.
    pub(crate) active_embedded_target: Option<EmbeddedInputTarget<E>>,
    /// The click count of the press that took `active_embedded_target`'s
    /// capture, which its release carries.
    pub(crate) active_embedded_click_count: core::num::NonZeroU32,
    /// The sink holding keyboard focus, kept across frames.
    pub(crate) focused_embedded_sink: Option<Rc<dyn EmbeddedInputSink>>,
    /// The interaction identity of the surface holding embedded focus —
    /// `None` when no surface does. Kept alongside `focused_embedded_sink`
    /// so keyboard traversal and `.focused(binding)` writes resolve the
    /// same owner the pointer focused.
    pub(crate) focused_embedded_key: Option<InteractionKey>,
    /// The `.focused()` binding of the surface holding embedded focus,
    /// captured while the target is emitted so unfocus writes still reach
    /// it after the target has been truncated or unmounted.
    pub(crate) focused_embedded_binding: Option<Binding<bool>>,
    /// Whether an input-method composition session is open on the focused
    /// sink, so pre-edit updates and commits form a well-formed W3C session.
    pub(crate) embedded_composing: bool,
    /// Whether the window itself is unfocused. While it is, no surface is
    /// told it holds focus — element-focus moves stay silent until the
    /// window is reactivated, when the holder hears a single `Focus(true)`.
    pub(crate) window_blurred: bool,
    pub(crate) native_view_occlusions: Vec<NativeViewOcclusion>,
    pub(crate) pointer_targets: Vec<PointerTarget<E>>,
    pub(crate) active_pointer_target: Option<PointerTarget<E>>,
    pub(crate) active_pointer: Option<(u64, PointerKind)>,
    /// The button that opened the active pointer sequence. Moves and
    /// releases report it to the gesture engine, which keeps a sequence to
    /// exactly one button (water-rs/waterui#1290).
    pub(crate) active_pointer_button: Option<PointerButton>,
    pub(crate) pending_pointer_press: Option<PendingPointerPress>,
    /// A touch/pen press-and-hold running toward the context-menu
    /// threshold, armed where a secondary press would resolve a menu.
    /// Kept across frames; its deadline joins
    /// [`SemanticCore::next_gesture_deadline`].
    #[cfg(feature = "menu")]
    pub(crate) pending_context_menu_hold: Option<PendingContextMenuHold>,
    pub(crate) keyboard_focus: Option<InteractionKey>,
    /// The cell owning `keyboard_focus`'s target, captured when focus
    /// arrived so the move away marks it even once the target is gone.
    pub(crate) keyboard_focus_owner: Weak<crate::renderer::NodeCell<E>>,
    pub(crate) keyboard_focus_binding: Option<Binding<bool>>,
    pub(crate) keyboard_focus_visible: bool,
    /// The `OnKeyPress` scopes enclosing every registration this frame —
    /// the longest common ancestor of the snapshot chains, and the chain an
    /// unconsumed key bubbles through while nothing holds keyboard focus at
    /// all. `None` both before the first registration and when no scope
    /// encloses them all; `root_key_chain_seen` tells the two apart.
    pub(crate) root_key_handlers: Option<Rc<KeyHandlerNode>>,
    /// Whether any registration has contributed a snapshot this frame.
    pub(crate) root_key_chain_seen: bool,
    /// Embedded surfaces that received a bubbled press, keyed by the key's
    /// W3C identity, so the matching release reaches the same sink rather
    /// than the focused one.
    pub(crate) bubbled_key_sinks: Vec<BubbledKeySink>,
    pub(crate) active_keyboard_target: Option<PointerTarget<E>>,
    /// Keyboard activation semantics for this runtime — see
    /// [`KeyboardActivation`]. Only the semantic runtime switches it from the
    /// rendered default.
    #[cfg(feature = "accessibility")]
    pub(crate) keyboard_activation: KeyboardActivation,
    pub(crate) modal_interaction: Option<ModalInteraction>,
    pub(crate) active_pointer_drag_target: Option<PointerAction<E>>,
    /// The node cell that registered `active_pointer_drag_target` —
    /// attribution for move-time marks.
    pub(crate) active_pointer_drag_owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    pub(crate) active_pointer_drag_dirty: Option<Dirty>,
    pub(crate) active_pointer_drag_signature: Option<(usize, usize)>,
    /// The interaction key of the target that captured the active pointer drag,
    /// kept so ending or dropping the drag always clears its `DRAGGED` state
    /// even after `pointer_targets` has been rebuilt.
    pub(crate) active_pointer_drag_key: Option<InteractionKey>,
    /// System-back targets registered this frame, in paint order. The last
    /// entry is the frontmost stack. Cleared with the other per-frame target
    /// lists.
    #[cfg(feature = "navigation")]
    pub(crate) back_targets: Vec<NavigationBackTarget<E>>,
    /// The system-back gesture in flight. Survives `reset_scene`, the same
    /// way `active_pointer_drag_target` does.
    #[cfg(feature = "navigation")]
    pub(crate) system_back: SystemBackGesture,
    /// The in-flight scrollbar-thumb drag, if any.
    pub(crate) active_scrollbar_drag: Option<ScrollbarDrag<E>>,
    pub(crate) cursor_targets: Vec<CursorTarget<E>>,
    pub(crate) window_drag_regions: Vec<WindowDragRegionTarget>,
    pub(crate) window_drag_requested: bool,
    pub(crate) hover_targets: Vec<HoverTarget<E>>,
    /// The press observers, outside dispatch ([`PointerObserver`]).
    pub(crate) pointer_observers: Vec<PointerObserver<E>>,
    pub(crate) drop_targets: Vec<DropTarget<E>>,
    pub(crate) active_drag: Option<ActiveDrag>,
    /// The in-flight OS file drag, if any — see [`OsFileDrag`].
    pub(crate) os_file_drag: Option<OsFileDrag>,
    #[cfg(feature = "menu")]
    pub(crate) context_menu_targets: Vec<ContextMenuTarget<E>>,
    pub(crate) interaction: InteractionEngine<E>,
    pub(crate) active_press_bounds: Option<kurbo::Rect>,
    pub(crate) active_press_origin: Option<kurbo::Point>,
    /// Last observed pointer position in window hit-test space, kept across
    /// frames so embedded GPU surfaces can derive their surface-local
    /// [`PointerState`](waterui_graphics::PointerState) at composite time.
    pub(crate) pointer_position: Option<kurbo::Point>,
    /// Where the current press started, tracked independently of widget press
    /// slots: a bare `GpuSurface` has no interaction slot, but its renderer
    /// still receives hit state through `GpuFrame::pointer`.
    pub(crate) pointer_press_origin: Option<kurbo::Point>,
    pub(crate) scroll_targets: Vec<ScrollTarget<E>>,
    /// The host's touch-drag scroll parameters, pushed by the runner each
    /// input dispatch — `None` only while the host cannot have them yet,
    /// a state a [`PointerKind::Touch`] press panics on rather than
    /// skipping the gesture.
    pub(crate) touch_scroll_config: Option<crate::platform::TouchScrollConfig>,
    /// The platform's multi-click and paste-shortcut conventions, pushed by
    /// the runner each input dispatch.
    pub(crate) input_conventions: crate::platform::InputConventions,
    /// The multi-click run of the last press, shared by every target that
    /// counts clicks.
    pub(crate) multi_click: MultiClickTracker,
    /// Where a surface paste reads the clipboard's text from.
    pub(crate) clipboard_read: ClipboardRead,
    /// Whether a trackpad scroll gesture has begun and not yet ended — the
    /// fingers are down. See `trackpad_scroll_phase`.
    pub(crate) trackpad_scroll_contact: bool,
    /// The paste queue of every surface that has one, by receiver identity.
    /// An entry lives while a sink or a pending paste holds its queue.
    #[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
    pub(crate) paste_queues: std::collections::HashMap<*const (), Weak<RefCell<PasteQueue>>>,
    /// The physical keys whose press was the paste shortcut of a focused
    /// surface, so the matching releases are consumed with them.
    pub(crate) paste_shortcut_keys: Vec<Code>,
    /// The touch-drag scroll gesture's in-flight claim, kept across frames
    /// like `active_pointer` — driven only by `PointerKind::Touch`
    /// sequences; mouse and pen pointers never arm it.
    pub(crate) touch_scroll: TouchScrollGesture<E>,
    /// What keeps each scroll view moving after a claimed touch let go of
    /// it — its fling and its relaxing stretch — at most one per scroll
    /// view. Each outlives the gesture state and ends when it settles,
    /// when a touch down inside its scroll view grabs it, or with its
    /// scroll view; a release or a claim on one scroll view never touches
    /// another's.
    pub(crate) scroll_motions: Vec<ScrollMotion>,
    /// The tree order of the candidate keyboard focus last rested on —
    /// kept after that focusable went hidden or unmounted so the next Tab
    /// resumes from the nearest still-visible focusable instead of
    /// restarting traversal from scratch.
    pub(crate) traversal_anchor: Option<usize>,
    /// Whether this frame's flush dropped the focused view's targets —
    /// the view went hidden or unmounted while holding focus. Read at the
    /// end of the frame: focus then relocates to the next focusable rather
    /// than dying until a pointer press re-grants it.
    pub(crate) focus_dropped_this_frame: bool,
    /// The modifier snapshot `InputEvent::ModifiersChanged` last reported —
    /// pointer targets read it at commit time because pointer events carry
    /// no modifier state of their own (toggle and Shift range selection).
    pub(crate) modifiers: Modifiers,
    /// Gesture regions live this frame, parallel to `pointer_targets` — the
    /// gesture engine owns the recognizers but not a bounds query the press
    /// path needs.
    pub(crate) gesture_regions: Vec<GestureRegion>,
    /// Overlay occluders live this frame, parallel to `pointer_targets` —
    /// `(bounds, order)` of each painted overlay panel. A press inside an
    /// occluder must not arm a content gesture beneath it, whatever kind of
    /// recognizer it carries: when the gesture engine picks its candidates
    /// at pointer-down, registrations with an order below the highest
    /// covering occluder's do not exist (water-rs/hydrolysis#260).
    pub(crate) gesture_occluders: Vec<(kurbo::Rect, usize)>,
    /// The clip stack of the paint layers currently open, in window hit-test
    /// space. Every entry is already intersected with the ones below it, so
    /// the top is the effective clip. A clip scope a program opens pushes the
    /// same rect it clips paint to and its close pops it, so a
    /// hit region flushed inside a scroll viewport can't outlive the paint
    /// clip (water-rs/hydrolysis#252).
    /// The window's logical bounds — the outermost clip every hittable point
    /// must land in. `set_window_viewport` mirrors it here each frame so the
    /// activation-point projection bounds its result the same way pointer
    /// input is bounded (water-rs/hydrolysis#27); `ZERO` before the first
    /// viewport assignment, which projects every point to an empty fragment.
    pub(crate) window_bounds: kurbo::Rect,
}

/// A platform view's window-space geometry: its frame through the paint
/// chain, that frame cut by the chain's clip, and the overscroll stretches
/// warping it with the region it draws into while they show.
pub struct PlatformGeometry {
    frame: kurbo::Rect,
    clip: kurbo::Rect,
    stretches: Vec<crate::platform_view::PlacementStretch>,
    stretch_region: Option<kurbo::Rect>,
}

impl PlatformGeometry {
    /// `local` at `placement`, with the chain's motions at `at` — at the
    /// placement clock's instant with `None`. Platform views place exactly
    /// as dev's per-frame record did: the paint chain supplies transform
    /// and clip with no hit or alpha gate, so a view under an unhittable
    /// scope still lands in its table and `visible` follows the clip.
    pub(crate) fn resolve(placement: &Placement, local: kurbo::Rect, at: Option<Instant>) -> Self {
        let (transform, clip, _alpha) = at.map_or_else(
            || placement.resolved_chain(false),
            |at| placement.resolved_paint_chain_at(at),
        );
        let frame = crate::renderer::transformed_rect(transform, local);
        let clipped = clip.map_or(frame, |clip| frame.intersect(clip));
        // The warp moves the view's content past its frame, inside the
        // stretching viewports: the host lays the view out in the frame
        // joined with them, cut by the paint chain's clip.
        let resolved = placement.resolved_stretches(at);
        let stretch_region = (!resolved.is_empty()).then(|| {
            let joined = resolved
                .iter()
                .fold(frame, |joined, stretch| joined.union(stretch.viewport));
            clip.map_or(joined, |clip| joined.intersect(clip))
        });
        let stretches = resolved
            .into_iter()
            .map(|stretch| crate::platform_view::PlacementStretch {
                params: stretch.params,
                strength: stretch.strength,
            })
            .collect();
        Self {
            frame,
            clip: clipped,
            stretches,
            stretch_region,
        }
    }

    /// Writes the geometry into the view's sink placement; its paint-order
    /// rank is the materialization's.
    pub(crate) fn write(self, placement: &mut crate::platform_view::PlatformViewPlacement) {
        let (frame, clipped) = (self.frame, self.clip);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "window coordinates fit f32 — same cast dev's placement math used"
        )]
        {
            placement.set_x(frame.x0 as f32);
            placement.set_y(frame.y0 as f32);
            placement.set_width(frame.width() as f32);
            placement.set_height(frame.height() as f32);
            placement.set_clip((clipped != frame).then(|| {
                [
                    clipped.x0 as f32,
                    clipped.y0 as f32,
                    clipped.width() as f32,
                    clipped.height() as f32,
                ]
            }));
            placement.set_stretch(
                self.stretches,
                self.stretch_region.map(|region| {
                    [
                        region.x0 as f32,
                        region.y0 as f32,
                        region.width() as f32,
                        region.height() as f32,
                    ]
                }),
            );
        }
        placement.set_visible(!clipped.is_zero_area());
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Places every platform view drawn under a running wrapper motion at
    /// the frame's instant (water-rs/waterui#2203). The engine moves the
    /// wrapper's layer on its own clock, but the host places a platform
    /// view, so it follows the track frame by frame — the one consumer
    /// that evaluates a motion per frame, and only while a track runs over
    /// a view. A track's end re-materializes the view at rest
    /// ([`PlacementClock::settle`](mount::PlacementClock::settle)).
    pub(crate) fn follow_platform_views(&mut self) {
        let now = self.frame_instant();
        for view in &mut self.materialized_platform_views {
            let Some(chain) = &view.following else {
                continue;
            };
            if !chain.runs(now) {
                continue;
            }
            PlatformGeometry::resolve(&chain.placement, chain.local, Some(now))
                .write(&mut view.placement);
        }
    }

    /// Drops every retained registration `cell` emitted — run when the
    /// cell enters a new record and when `retire_subtree` sweeps a dead
    /// subtree. Taking the cell's bucket is the whole purge: entries live
    /// per owner, so the retire is O(its count) with no registry sweep.
    pub(crate) fn purge_registrations(&self, cell: &Rc<crate::renderer::NodeCell<E>>) {
        let Some(regs) = cell.registrations.borrow_mut().take() else {
            return;
        };
        for entry in &regs.scroll_targets {
            self.retained
                .release_scroll_owner(entry.payload.handle.cache_key(), cell);
        }
        self.retained.stale.set(true);
    }

    /// Rebuilds the flat lists consumers read from the retained
    /// registries: every live owner's bucket contributes its entries, each
    /// resolves its region through the placement chain it was anchored at,
    /// and the merged paint sort assigns the `order` rank — the same
    /// globally comparable sequence dev's per-frame registration counter
    /// minted. Each kind passes the gate of its [`HitClasses`] on the
    /// structural chain, keeping dev's two mechanisms distinct:
    ///
    /// - a *removal* — `Hittable(false)` truncated the input kinds
    ///   (pointer targets with their occluder and scrollbar presses,
    ///   gestures, cursor, hover, scroll, text and embedded inputs); the
    ///   context-menu preview truncated those plus drop, context-menu and
    ///   native-occlusion entries. A hovered target a removal drops has its
    ///   hover cleared here, as the truncation did.
    /// - the *alpha gate* — dev's `hit_test_opacity` (inactive pages,
    ///   exiting overlays, entries mid-transition) withheld the input
    ///   kinds, drop and context-menu targets and gesture occluders.
    ///
    /// Back targets, modal scopes and platform views pass no gate. Drop,
    /// context-menu, occluder, occlusion and platform-view geometry resolves
    /// through the paint chain; platform views stage into
    /// `materialized_platform_views` for the one frame-end `record` step.
    /// No-op while neither a registry write nor a placement write has
    /// landed since the last materialization.
    #[expect(
        clippy::too_many_lines,
        reason = "each kind materializes with the same resolve-and-rank pattern; splitting it would hide that the lists are one merged order"
    )]
    pub(crate) fn materialize_registries(&mut self) {
        // Staged = resolved window-space geometry plus the paint-order key
        // that ranks it; `order` fields on the flat records are only
        // comparable because the materialized rank is assigned after a
        // global sort across every kind.
        struct Staged<T> {
            entry_order: mount::PaintOrder,
            payload: T,
            window: kurbo::Rect,
        }

        // Platform-view records defer their `table.record` to the frame-end
        // step — the staged sort keeps the one-write-per-frame contract.
        struct StagedPlatform<E: crate::text::TextEngine> {
            order: mount::PaintOrder,
            table: Rc<RefCell<crate::platform_view::PlatformViewTable>>,
            placement: crate::platform_view::PlatformViewPlacement,
            geometry: PlatformGeometry,
            following: Option<crate::renderer::FollowedChain>,
            #[cfg(any(test, hydrolysis_hwui))]
            owner: Weak<mount::NodeCell<E>>,
            #[cfg(any(test, hydrolysis_hwui))]
            local: kurbo::Rect,
            #[cfg(not(any(test, hydrolysis_hwui)))]
            _phantom: std::marker::PhantomData<fn() -> E>,
        }

        let epoch = self.placement_clock.epoch();
        let stale = self.retained.stale.replace(false);
        if !stale && epoch == self.materialized_epoch {
            return;
        }
        // A kind the structural chain admits resolves its geometry through
        // the paint chain.
        let paint_gate = |placement: &Placement,
                          class: HitClasses|
         -> Option<(kurbo::Affine, Option<kurbo::Rect>)> {
            placement.admits(class).then(|| {
                let (transform, clip, _) = placement.resolved_chain(false);
                (transform, clip)
            })
        };
        let now = self.frame_instant();
        let mut cleared_hover: Vec<Weak<crate::renderer::NodeCell<E>>> = Vec::new();

        self.materialized_epoch = epoch;

        let mut orders: Vec<mount::PaintOrder> = Vec::new();
        let mut staged_pointer: Vec<Staged<PointerTarget<E>>> = Vec::new();
        let mut staged_gestures: Vec<Staged<mount::RegisteredGesture<E>>> = Vec::new();
        let mut staged_occluders: Vec<(mount::PaintOrder, kurbo::Rect)> = Vec::new();
        let mut staged_cursor: Vec<Staged<CursorTarget<E>>> = Vec::new();
        let mut staged_window_drag_regions: Vec<Staged<WindowDragRegionTarget>> = Vec::new();
        let mut staged_hover: Vec<Staged<HoverTarget<E>>> = Vec::new();
        let mut staged_observers: Vec<PointerObserver<E>> = Vec::new();
        let mut staged_drop: Vec<Staged<DropTarget<E>>> = Vec::new();
        #[cfg(feature = "menu")]
        let mut staged_menus: Vec<Staged<ContextMenuTarget<E>>> = Vec::new();
        let mut staged_scroll: Vec<Staged<ScrollTarget<E>>> = Vec::new();
        let mut staged_text: Vec<Staged<TextInputTarget<E>>> = Vec::new();
        let mut staged_embedded: Vec<Staged<EmbeddedInputTarget<E>>> = Vec::new();
        let mut staged_occlusions: Vec<Staged<NativeViewOcclusion>> = Vec::new();
        let mut staged_platform: Vec<StagedPlatform<E>> = Vec::new();
        #[cfg(feature = "navigation")]
        let mut staged_back: Vec<Staged<crate::renderer::NavigationBackTarget<E>>> = Vec::new();
        let mut modal: Option<(mount::PaintOrder, crate::theme::ModalInteraction)> = None;

        for cell in self.retained.owners() {
            let mut slot = cell.registrations.borrow_mut();
            let Some(regs) = slot.as_mut() else {
                continue;
            };

            for entry in &regs.pointer_targets {
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload.clone();
                    payload.bounds = resolved.rect;
                    payload.to_local = entry.region.placement.resolved_transform(true).inverse();
                    orders.push(entry.order.clone());
                    staged_pointer.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window: resolved.rect,
                    });
                }
            }

            for entry in &regs.gesture_regions {
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    // Events leave the engine in the region's own space,
                    // origin at its top-left: the inverse of the hit chain,
                    // then the region's offset within its node.
                    let to_local = kurbo::Affine::translate(-entry.region.local.origin().to_vec2())
                        * entry.region.placement.resolved_transform(true).inverse();
                    let target = &entry.payload.target;
                    orders.push(entry.order.clone());
                    staged_gestures.push(Staged {
                        entry_order: entry.order.clone(),
                        payload: mount::RegisteredGesture {
                            owner: entry.payload.owner.clone(),
                            target: target.with_placement_depth_and_group(
                                GesturePlacement::new(resolved.rect, to_local),
                                target.depth,
                                target.group_id,
                            ),
                            owners: entry.payload.owners.clone(),
                        },
                        window: resolved.rect,
                    });
                }
            }

            for entry in &regs.gesture_occluders {
                if let Some((transform, clip)) =
                    paint_gate(&entry.region.placement, HitClasses::GESTURE_OCCLUDER)
                {
                    let rect = crate::renderer::transformed_rect(transform, entry.region.local);
                    let rect = clip.map_or(rect, |clip| rect.intersect(clip));
                    orders.push(entry.order.clone());
                    staged_occluders.push((entry.order.clone(), rect));
                }
            }

            for entry in &regs.cursor_targets {
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload.clone();
                    payload.bounds = resolved.rect;
                    orders.push(entry.order.clone());
                    staged_cursor.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window: resolved.rect,
                    });
                }
            }

            for entry in &regs.window_drag_regions {
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload;
                    payload.bounds = resolved.rect;
                    orders.push(entry.order.clone());
                    staged_window_drag_regions.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window: resolved.rect,
                    });
                }
            }

            // A hover target outliving its widget's bind is dead weight:
            // the engine drops the slot's state at frame end, so staging
            // an unbound slot would leave a target that can only panic on
            // read. Entries gated out by the hit chain simply miss the
            // flat list; a target a removal gate dropped has its hover
            // cleared below, matching dev's truncation.
            regs.hover_targets.retain(|entry| {
                self.hit_test
                    .interaction
                    .key_active(&entry.payload.slot.key)
            });
            for entry in &regs.hover_targets {
                if entry.region.placement.removes(HitClasses::INPUT) {
                    let slot = &entry.payload.slot;
                    let handles = entry.payload.handles.as_ref();
                    if self.hit_test.interaction.hovering(slot)
                        || handles.is_some_and(|handles| handles.hovering())
                    {
                        self.hit_test.interaction.set_hovering(slot, false);
                        if let Some(handles) = handles {
                            handles.set_hovering(false, now);
                        }
                        cleared_hover.push(entry.owner.clone());
                    }
                    continue;
                }
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload.clone();
                    payload.bounds = resolved.rect;
                    payload.to_local = entry.region.placement.resolved_transform(true).inverse();
                    orders.push(entry.order.clone());
                    staged_hover.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window: resolved.rect,
                    });
                }
            }

            // An observer outside the structural input chain is gone; one
            // inside it resolves like a hover target, with no paint rank —
            // it takes no part in ordering.
            for entry in &regs.pointer_observers {
                if entry.region.placement.removes(HitClasses::INPUT) {
                    continue;
                }
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload.clone();
                    payload.bounds = resolved.rect;
                    payload.to_local = entry.region.placement.resolved_transform(true).inverse();
                    staged_observers.push(payload);
                }
            }

            for entry in &regs.drop_targets {
                if let Some((transform, clip)) =
                    paint_gate(&entry.region.placement, HitClasses::DROP)
                {
                    let mut payload = entry.payload.clone();
                    payload.bounds =
                        crate::renderer::transformed_rect(transform, entry.region.local);
                    if let Some(clip) = clip {
                        payload.bounds = payload.bounds.intersect(clip);
                    }
                    orders.push(entry.order.clone());
                    let window = payload.bounds;

                    staged_drop.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window,
                    });
                }
            }

            #[cfg(feature = "menu")]
            for entry in &regs.context_menu_targets {
                if let Some((transform, clip)) =
                    paint_gate(&entry.region.placement, HitClasses::CONTEXT_MENU)
                {
                    let mut payload = entry.payload.clone();
                    payload.bounds =
                        crate::renderer::transformed_rect(transform, entry.region.local);
                    if let Some(clip) = clip {
                        payload.bounds = payload.bounds.intersect(clip);
                    }
                    orders.push(entry.order.clone());
                    let window = payload.bounds;

                    staged_menus.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window,
                    });
                }
            }

            for entry in &regs.scroll_targets {
                if let Some(resolved) = entry.region.placement.resolve_hit(entry.region.local) {
                    let mut payload = entry.payload.clone();
                    payload.bounds = resolved.rect;
                    orders.push(entry.order.clone());
                    staged_scroll.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window: resolved.rect,
                    });
                }
            }

            // Text inputs keep four rectangles (field, cursor area, text
            // bounds, text clip) under the hit chain plus the clip
            // intersect, behind the input gate.
            for entry in &regs.text_input_targets {
                if !entry.region.placement.admits(HitClasses::INPUT) {
                    continue;
                }
                let (transform, clip, _) = entry.region.placement.resolved_chain(true);
                let mut target = entry.payload.clone();
                let local = entry.region.local;
                target.bounds = crate::renderer::transformed_rect(transform, local);
                // The laid-out frame resolves in the same window
                // coordinates without the clip: the §7.1 clearance reads
                // it for the field's real rectangle once `bounds` has
                // degenerated to a clip edge.
                target.frame = target.bounds;
                if let Some(clip) = clip {
                    target.bounds = target.bounds.intersect(clip);
                }
                target.cursor_area =
                    crate::renderer::transformed_rect(transform, target.cursor_area);
                target.text_bounds =
                    crate::renderer::transformed_rect(transform, target.text_bounds);
                target.text_clip_bounds =
                    crate::renderer::transformed_rect(transform, target.text_clip_bounds);
                orders.push(entry.order.clone());
                staged_text.push(Staged {
                    entry_order: entry.order.clone(),
                    payload: target,
                    window: local,
                });
            }

            // Embedded input targets resolve to the inverse transform +
            // hit clip.
            for entry in &regs.embedded_input_targets {
                if !entry.region.placement.admits(HitClasses::INPUT) {
                    continue;
                }
                let (transform, clip, _) = entry.region.placement.resolved_chain(true);
                let mut target = entry.payload.clone();
                target.inverse_transform = transform.inverse();
                target.hit_clip = clip;
                orders.push(entry.order.clone());
                staged_embedded.push(Staged {
                    entry_order: entry.order.clone(),
                    payload: target,
                    window: entry.region.local,
                });
            }

            for entry in &regs.native_view_occlusions {
                if let Some((transform, clip)) =
                    paint_gate(&entry.region.placement, HitClasses::NATIVE_OCCLUSION)
                {
                    let mut payload = entry.payload.clone();
                    payload.bounds =
                        crate::renderer::transformed_rect(transform, entry.region.local);
                    if let Some(clip) = clip {
                        payload.bounds = payload.bounds.intersect(clip);
                    }
                    orders.push(entry.order.clone());
                    let window = payload.bounds;

                    staged_occlusions.push(Staged {
                        entry_order: entry.order.clone(),
                        payload,
                        window,
                    });
                }
            }

            // Platform views place exactly as dev's per-frame record did:
            // the paint chain supplies transform and clip with no hit or
            // alpha gate — a view under an unhittable scope still lands in
            // its table, and `visible` follows the clip.
            for entry in &regs.platform_view_placements {
                let placement = &entry.region.placement;
                // A view drawn under a wrapper's motion follows the track
                // every frame; the chain is kept for that.
                let motions = placement.paint_chain_motions();
                let following = (!motions.is_empty()).then(|| crate::renderer::FollowedChain {
                    placement: Rc::clone(placement),
                    local: entry.region.local,
                    motions,
                });
                orders.push(entry.order.clone());
                staged_platform.push(StagedPlatform {
                    order: entry.order.clone(),
                    table: Rc::clone(&entry.payload.table),
                    placement: entry.payload.placement.clone(),
                    geometry: PlatformGeometry::resolve(placement, entry.region.local, None),
                    following,
                    #[cfg(any(test, hydrolysis_hwui))]
                    owner: entry.owner.clone(),
                    #[cfg(any(test, hydrolysis_hwui))]
                    local: entry.region.local,
                    #[cfg(not(any(test, hydrolysis_hwui)))]
                    _phantom: std::marker::PhantomData,
                });
            }

            // Back targets carry no geometry — order is their only
            // resolved datum, so they stage into the rank sort like
            // everything else. No gate applies: dev registered them under
            // neither its truncation nor its hit opacity.
            #[cfg(feature = "navigation")]
            for entry in &regs.back_targets {
                orders.push(entry.order.clone());
                staged_back.push(Staged {
                    entry_order: entry.order.clone(),
                    payload: entry.payload.clone(),
                    window: entry.region.local,
                });
            }

            // Modal scope: the frontmost entry, ungated as on dev.
            for entry in &regs.modal_scope {
                if modal.as_ref().is_none_or(|(order, _)| entry.order > *order) {
                    modal = Some((entry.order.clone(), entry.payload.clone()));
                }
            }
        }

        // A hover a removal gate cleared repaints its owner, the same mark
        // `HoverSync` raises for a hover change.
        for owner in cleared_hover {
            Self::mark_owner(&owner, Dirty::LAYOUT);
        }

        // The merged paint sort gives every materialized `order` — the same
        // globally comparable sequence the per-frame counter minted.
        orders.sort();
        orders.dedup();
        let rank = |order: &mount::PaintOrder| -> usize {
            orders
                .binary_search(order)
                .expect("hydrolysis retained order missing from merged sort")
        };

        let pointer_targets = &mut self.hit_test.pointer_targets;
        pointer_targets.clear();
        for staged in staged_pointer {
            let mut target = staged.payload;
            target.order = rank(&staged.entry_order);
            pointer_targets.push(target);
        }

        // Rebuild the gesture engine's target list in the same rank: the
        // registered recognizers persist in the retained payloads, so an
        // in-flight gesture survives both re-records and reparents.
        let gesture_regions = &mut self.hit_test.gesture_regions;
        gesture_regions.clear();
        let mut targets = Vec::new();
        self.gesture_engine.swap_targets(&mut targets);
        targets.clear();
        for staged in staged_gestures {
            let order = rank(&staged.entry_order);
            let mut target = staged.payload.target;
            target.order = order;
            self.gesture_engine.register_existing_target(target);
            gesture_regions.push(crate::renderer::GestureRegion {
                bounds: staged.window,
                order,
                owners: staged.payload.owners,
            });
        }

        let gesture_occluders = &mut self.hit_test.gesture_occluders;
        gesture_occluders.clear();
        for (order, rect) in staged_occluders {
            gesture_occluders.push((rect, rank(&order)));
        }

        let cursor_targets = &mut self.hit_test.cursor_targets;
        cursor_targets.clear();
        cursor_targets.extend(staged_cursor.into_iter().map(|staged| staged.payload));

        let window_drag_regions = &mut self.hit_test.window_drag_regions;
        window_drag_regions.clear();
        for staged in staged_window_drag_regions {
            let mut target = staged.payload;
            target.order = rank(&staged.entry_order);
            window_drag_regions.push(target);
        }

        let hover_targets = &mut self.hit_test.hover_targets;
        hover_targets.clear();
        hover_targets.extend(staged_hover.into_iter().map(|staged| staged.payload));

        self.hit_test.pointer_observers = staged_observers;

        let drop_targets = &mut self.hit_test.drop_targets;
        drop_targets.clear();
        for staged in staged_drop {
            let mut target = staged.payload;
            target.key.order = rank(&staged.entry_order);
            drop_targets.push(target);
        }

        #[cfg(feature = "menu")]
        {
            let context_menu_targets = &mut self.hit_test.context_menu_targets;
            context_menu_targets.clear();
            for staged in staged_menus {
                let mut target = staged.payload;
                target.order = rank(&staged.entry_order);
                context_menu_targets.push(target);
            }
        }

        let scroll_targets = &mut self.hit_test.scroll_targets;
        scroll_targets.clear();
        for staged in staged_scroll {
            let mut target = staged.payload;
            target.order = rank(&staged.entry_order);
            scroll_targets.push(target);
        }

        {
            let text_input_targets = &mut self.text_editing.text_input_targets;
            text_input_targets.clear();
            for staged in staged_text {
                let mut target = staged.payload;
                target.order = rank(&staged.entry_order);
                text_input_targets.push(target);
            }
        }
        let embedded_input_targets = &mut self.hit_test.embedded_input_targets;
        embedded_input_targets.clear();
        for staged in staged_embedded {
            let mut target = staged.payload;
            target.order = rank(&staged.entry_order);
            embedded_input_targets.push(target);
        }

        let native_view_occlusions = &mut self.hit_test.native_view_occlusions;
        native_view_occlusions.clear();
        for staged in staged_occlusions {
            let mut occlusion = staged.payload;
            occlusion.order = rank(&staged.entry_order);
            native_view_occlusions.push(occlusion);
        }

        // Platform-view sink records in paint order — staged, then written
        // once per frame by `record_platform_views` at frame end.
        staged_platform.sort_by(|a, b| a.order.cmp(&b.order));
        self.materialized_platform_views.clear();
        self.materialized_platform_views
            .extend(staged_platform.into_iter().map(|staged| {
                let mut placement = staged.placement;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a paint-order rank fits u32 — same cast dev's placement math used"
                )]
                placement.set_order(rank(&staged.order) as u32);
                staged.geometry.write(&mut placement);
                crate::renderer::MaterializedPlatformView {
                    table: staged.table,
                    placement,
                    following: staged.following,
                    #[cfg(any(test, hydrolysis_hwui))]
                    owner: staged.owner,
                    #[cfg(any(test, hydrolysis_hwui))]
                    local: staged.local,
                    #[cfg(not(any(test, hydrolysis_hwui)))]
                    _phantom: std::marker::PhantomData,
                }
            }));

        #[cfg(feature = "navigation")]
        {
            self.hit_test.back_targets = staged_back
                .into_iter()
                .map(|staged| staged.payload)
                .collect();
        }

        self.hit_test.modal_interaction = modal.map(|(_, payload)| payload);

        let mut chain_seen = false;
        let mut chain: Option<Rc<KeyHandlerNode>> = None;
        let mut fold = |key_handlers: &Option<Rc<KeyHandlerNode>>| {
            if chain_seen {
                chain = common_key_handler_scope(chain.take(), key_handlers.clone());
            } else {
                chain_seen = true;
                chain.clone_from(key_handlers);
            }
        };
        for target in &self.hit_test.pointer_targets {
            fold(&target.key_handlers);
        }
        for target in &self.hit_test.embedded_input_targets {
            fold(&target.key_handlers);
        }
        for target in &self.text_editing.text_input_targets {
            fold(&target.key_handlers);
        }
        // The semantic walk emits no pointer/text targets — its key scopes
        // live on the focus links instead, so they fold in too. Same
        // common-ancestor fold as dev's per-registration one.
        #[cfg(feature = "accessibility")]
        for chain_snapshot in self.accessibility.focus_key_handlers.values() {
            fold(chain_snapshot);
        }
        self.hit_test.root_key_chain_seen = chain_seen;
        self.hit_test.root_key_handlers = chain;

        // The pointer-drag liveness check runs here, once per
        // materialization: a target whose owner retired or gated out has
        // left the flat list, so the stale drag is dropped then.
        self.ensure_active_pointer_drag_target_is_live();
        self.end_orphaned_touch_input();
    }

    /// Ends the touch input that outlives its target: a scroll motion whose
    /// scroll view no registered `ScrollTarget` holds any more, and a
    /// delayed press whose key no live node binds. Both end with their
    /// owner, so the next motion tick or release never resolves a retired
    /// owner; the press drops the tap it armed with it, as a touch move
    /// cancels one.
    fn end_orphaned_touch_input(&mut self) {
        let mut motions = core::mem::take(&mut self.hit_test.scroll_motions);
        motions.retain(|motion| {
            self.try_scroll_target_owner(motion.handle().cache_key())
                .is_some()
        });
        self.hit_test.scroll_motions = motions;
        if self
            .hit_test
            .pending_pointer_press
            .as_ref()
            .is_some_and(|pending| {
                !self.hit_test.interaction.key_active(&pending.slot.key)
                    || self.try_key_owner(&pending.slot.key).is_none()
            })
        {
            self.hit_test.pending_pointer_press = None;
            self.cancel_tracked_press();
            self.hit_test.active_pointer_target = None;
            self.hit_test.active_press_bounds = None;
            self.hit_test.active_press_origin = None;
        }
    }

    /// The topmost placed platform view whose frame and clip cover `point`
    /// (window logical coordinates, the space the placements are in) —
    /// `None` when no view is drawn there. The
    /// GPU band's ordered hit test asks this instead of an encoder record.
    #[cfg(any(test, hydrolysis_hwui, hydrolysis_cherenkov))]
    // Alive on Android's Cherenkov painters — HWUI asks its encoder instead.
    #[cfg_attr(not(hydrolysis_android_cherenkov), allow(dead_code))]
    pub(crate) fn platform_view_at(&self, point: kurbo::Point) -> Option<u64> {
        self.materialized_platform_views
            .iter()
            .filter(|staged| {
                let placement = &staged.placement;
                let (x, y, w, h) = (
                    f64::from(placement.x()),
                    f64::from(placement.y()),
                    f64::from(placement.width()),
                    f64::from(placement.height()),
                );
                let inside = kurbo::Rect::new(x, y, x + w, y + h).contains(point)
                    && placement.clip().is_none_or(|clip| {
                        let (cx, cy, cw, ch) = (
                            f64::from(clip[0]),
                            f64::from(clip[1]),
                            f64::from(clip[2]),
                            f64::from(clip[3]),
                        );
                        kurbo::Rect::new(cx, cy, cx + cw, cy + ch).contains(point)
                    });
                placement.visible() && inside
            })
            .max_by_key(|staged| staged.placement.order())
            .map(|staged| staged.placement.id())
    }

    /// Whether Hydrolysis takes the hit at `point` (window hit-test space)
    /// over the platform view placed as `view` — an interactive target
    /// painted above the view covers the point. The same rule hosted planes
    /// publish ([`HitTestState::interactive_regions_above`]).
    ///
    /// When this frame placed no platform view `view` — the caller must name
    /// a view the same frame's placements bound — the call is a contract
    /// violation and reports the point as not occluded, so the platform view
    /// takes the hit.
    #[cfg(any(test, hydrolysis_hwui, hydrolysis_cherenkov))]
    #[cfg_attr(all(not(target_os = "android"), not(test)), expect(dead_code))]
    pub(crate) fn platform_view_occluded(&self, view: u64, point: kurbo::Point) -> bool {
        let Some(placed) = self
            .materialized_platform_views
            .iter()
            .find(|placed| placed.placement.id() == view)
        else {
            contract_violation!(
                "hydrolysis: platform view {view} is not placed in the current frame; the point is not occluded"
            );
            return false;
        };
        self.hit_test
            .interactive_regions_above(
                placed.placement.order() as usize,
                &self.text_editing.text_input_targets,
            )
            .any(|bounds| bounds.contains(point))
    }
}

impl<E: crate::text::TextEngine> HitTestState<E> {
    /// Records a primary press on an editable target.
    pub(crate) const fn note_activation(&mut self) {
        self.activations = self
            .activations
            .checked_add(1)
            .expect("text input activation count overflow");
    }

    /// The press count [`Self::note_activation`] maintains.
    pub(crate) const fn activations(&self) -> u64 {
        self.activations
    }

    /// The flat lists are materialized views of the retained registries —
    /// `reset_scene` no longer clears them; the interaction engine's own
    /// per-frame begin stays, since its handles live outside the registries.
    pub(crate) fn begin_rebuild_frame(&mut self) {
        self.focus_dropped_this_frame = false;
        self.interaction.begin_rebuild_frame();
    }

    pub(crate) fn finish_rebuild_frame(&mut self, text_inputs: &[TextInputTarget<E>]) {
        self.interaction.finish_rebuild_frame();
        self.retire_absent_embedded_focus();
        self.publish_native_view_occlusion(text_inputs);
    }

    /// Moves embedded focus to `index` — the single transition every
    /// focus path (pointer press, keyboard traversal, `.focused(binding)`,
    /// structural retirement) shares. Sends `Focus(false)` to the outgoing
    /// sink — cancelling an open composition first — then `Focus(true)` to
    /// the incoming one, and mirrors the move into the surfaces'
    /// `.focused()` bindings where they exist. `None` releases focus
    /// entirely. Returns whether the focused owner changed.
    pub(crate) fn set_embedded_focus_index(&mut self, index: Option<usize>) -> bool {
        let next_key = index.map(|i| self.embedded_input_targets[i].interaction_key.clone());
        if self.focused_embedded_key == next_key {
            return false;
        }
        if let Some(binding) = self.focused_embedded_binding.take() {
            binding.set(false);
        }
        if let Some(sink) = self.focused_embedded_sink.take() {
            if self.embedded_composing {
                self.embedded_composing = false;
                sink.composition_cancel();
            }
            if !self.window_blurred {
                sink.set_focus(false);
            }
        }
        self.focused_embedded_key = next_key;
        self.focused_embedded_sink = index.map(|i| Rc::clone(&self.embedded_input_targets[i].sink));
        self.focused_embedded_binding =
            index.and_then(|i| self.embedded_input_targets[i].focus_binding.clone());
        if let Some(binding) = self.focused_embedded_binding.as_ref() {
            binding.set(true);
        }
        if let Some(sink) = self.focused_embedded_sink.as_ref()
            && !self.window_blurred
        {
            sink.set_focus(true);
        }
        true
    }

    /// Drops keyboard focus and pointer capture held by an embedded surface
    /// that is no longer in the scene.
    ///
    /// `embedded_input_targets` is emitted afresh every frame, so a focused
    /// sink missing from it has left the tree. Nothing else clears it: focus
    /// was only released by a pointer-down that missed every surface, and the
    /// sink kept the pruned page alive, so after navigating away from a web
    /// view every keystroke went to an invisible document for the rest of the
    /// session and no shortcut, text field or Escape received anything again.
    ///
    /// Presence is decided by [`EmbeddedInputSink::identity`], not by the sink
    /// allocation: a frame registers freshly built sinks for the same
    /// surfaces, so comparing allocations would retire focus every frame.
    fn retire_absent_embedded_focus(&mut self) {
        let present = |sink: &Rc<dyn EmbeddedInputSink>| {
            self.embedded_input_targets
                .iter()
                .any(|target| target.sink.identity() == sink.identity())
        };
        let focus_left = self
            .focused_embedded_sink
            .as_ref()
            .is_some_and(|sink| !present(sink));
        let capture_left = self
            .active_embedded_target
            .as_ref()
            .is_some_and(|target| !present(&target.sink));
        if focus_left {
            // Only the embedded slot retires here: the surface's
            // `InteractionKey` is also dead to
            // `validate_focused_text_input_after_flush`, which clears the
            // keyboard-focus slot through the shared setter so the focus
            // binding and the semantic focus node release together. The
            // end of the frame relocates the freed focus.
            self.focus_dropped_this_frame = true;
            self.set_embedded_focus_index(None);
        }
        if capture_left {
            self.active_embedded_target = None;
        }
    }

    /// Publishes, for each registered native subview, the rects where
    /// `WaterUI`-drawn interactive content sits above it.
    #[cfg_attr(
        not(all(hydrolysis_hosted, hydrolysis_gpu)),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "no hosted content exists on targets without system-compositor planes"
        )
    )]
    fn publish_native_view_occlusion(&self, text_inputs: &[TextInputTarget<E>]) {
        #[cfg(not(all(hydrolysis_hosted, hydrolysis_gpu)))]
        let _ = text_inputs;
        #[cfg(all(hydrolysis_hosted, hydrolysis_gpu))]
        for occlusion in &self.native_view_occlusions {
            let rects: Vec<kurbo::Rect> = self
                .interactive_regions_above(occlusion.order, text_inputs)
                .map(|bounds| bounds.intersect(occlusion.bounds))
                .filter(|overlap| !overlap.is_zero_area())
                .collect();
            occlusion.sink.publish(rects);
        }
    }

    /// The window hit-test rects of every interactive target painted above
    /// a native view flushed at `order` — pointer targets, text inputs and
    /// embedded input targets. This is the one rule deciding where
    /// Hydrolysis takes a hit over a native view: a hosted plane publishes
    /// these rects, and an Android platform view is refused at a point one
    /// of them covers. Self-drawn content that registered no target never
    /// blocks a native view. Embedded targets answer their transformed
    /// bounding box, as every rect here is axis-aligned.
    #[cfg(any(hydrolysis_hosted, hydrolysis_cherenkov, test))]
    fn interactive_regions_above<'a>(
        &'a self,
        order: usize,
        text_inputs: &'a [TextInputTarget<E>],
    ) -> impl Iterator<Item = kurbo::Rect> + 'a {
        let regions = self
            .pointer_targets
            .iter()
            .map(|target| (target.order, target.bounds))
            .chain(
                text_inputs
                    .iter()
                    .map(|target| (target.order, target.bounds)),
            );
        regions
            .chain(self.embedded_input_targets.iter().map(|target| {
                (
                    target.order,
                    target
                        .inverse_transform
                        .inverse()
                        .transform_rect_bbox(target.local_bounds),
                )
            }))
            .filter(move |(above, _)| *above > order)
            .map(|(_, bounds)| bounds)
    }

    pub(crate) fn cursor_target_at(
        &self,
        point: kurbo::Point,
    ) -> (CursorStyle, Option<kurbo::Rect>) {
        self.cursor_targets
            .iter()
            .rev()
            .find(|target| target.bounds.contains(point))
            .map_or((CursorStyle::Arrow, None), |target| {
                (target.style, Some(target.bounds))
            })
    }

    #[cfg(test)]
    pub(crate) fn cursor_style_at(&self, point: kurbo::Point) -> CursorStyle {
        self.cursor_target_at(point).0
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    pub(crate) fn cursor_target_at_point(
        &self,
        point: kurbo::Point,
    ) -> (CursorStyle, Option<kurbo::Rect>) {
        if let Some(target) = &self.hit_test.active_embedded_target
            && self.embedded_target_is_modal_live(target)
            && let Some(style) = target.sink.cursor_style()
        {
            return (style, None);
        }
        if let Some((index, _)) = self.topmost_embedded_target_at(point)
            && let Some(style) = self.hit_test.embedded_input_targets[index]
                .sink
                .cursor_style()
        {
            return (style, None);
        }
        self.hit_test.cursor_target_at(point)
    }
}

impl<E: crate::text::TextEngine> HitTestState<E> {
    /// Reconciles every hover target with the pointer. `None` means the
    /// pointer left the window: no target contains it, so every active
    /// hover ends and its exit handler runs.
    pub(crate) fn sync_hover_targets(
        &mut self,
        point: Option<kurbo::Point>,
        env: &Environment,
        dispatch_move: bool,
        now: Instant,
    ) -> HoverSync {
        let mut sync = HoverSync::default();
        for target in &mut self.hover_targets {
            // The slot's bind can lapse after the target staged (a frame-end
            // prune that ran between materialization and this dispatch):
            // an unbound slot reads as not hovered.
            if !self.interaction.key_active(&target.slot.key) {
                continue;
            }
            let contains = point.is_some_and(|point| target.bounds.contains(point));
            let slot_hovering = self.interaction.hovering(&target.slot);
            if contains != slot_hovering {
                self.interaction.set_hovering(&target.slot, contains);
                let mut chrome = false;
                let mut repaint = true;
                if let Some(handles) = &target.handles {
                    // Replayable state layer: the hover alpha animates through
                    // its retained draw, no structural rebuild needed unless
                    // the widget's chrome samples interaction state directly.
                    // Engine-realized chrome took the change as live operands:
                    // nothing in the tree changed, and the engine surface wakes
                    // the host for the frame that animates them.
                    handles.set_hovering(contains, now);
                    match handles.repaint() {
                        Some(bits) if bits == Dirty::LAYOUT => chrome = true,
                        Some(_) => sync.visual_changed = true,
                        None => repaint = false,
                    }
                }
                if contains {
                    if let Some(on_enter) = target.on_enter.as_mut() {
                        chrome |= (on_enter.borrow_mut())(env);
                    }
                } else if let Some(on_exit) = target.on_exit.as_mut() {
                    chrome |= (on_exit.borrow_mut())(env);
                }
                if chrome {
                    sync.chrome_keys.push(target.slot.key.clone());
                } else if repaint {
                    sync.paint_keys.push(target.slot.key.clone());
                }
            }
            if contains
                && dispatch_move
                && let Some(point) = point
                && let Some(on_move) = target.on_move.as_mut()
                && (on_move.borrow_mut())(target.to_local * point, env)
            {
                sync.chrome_keys.push(target.slot.key.clone());
            }
            sync.handler_changed = !sync.chrome_keys.is_empty();
        }
        sync
    }

    /// The topmost drop target under `point` that accepts `payload`. A
    /// destination that does not accept the drag's payload is skipped — it is
    /// neither hovered nor delivered.
    fn topmost_drop_target_index_at_point(
        &self,
        point: kurbo::Point,
        payload: &DragPayload,
    ) -> Option<usize> {
        self.drop_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| {
                target.bounds.contains(point) && target.destination.borrow().accepts(payload)
            })
            .max_by(|(left_index, left), (right_index, right)| {
                SemanticCore::<E>::target_hit_priority(left.key.depth, left.key.order, *left_index)
                    .cmp(&SemanticCore::<E>::target_hit_priority(
                        right.key.depth,
                        right.key.order,
                        *right_index,
                    ))
            })
            .map(|(index, _)| index)
    }

    fn drop_target_with_key(&self, key: DropTargetKey) -> Option<DropTarget<E>> {
        self.drop_targets
            .iter()
            .find(|target| target.key == key)
            .cloned()
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// The environment a drop destination's callbacks run in: the
    /// environment captured where the destination was declared, layered over
    /// the runtime's.
    fn drop_target_env(target: &DropTarget<E>, runtime_env: &Environment) -> Environment {
        target.env.layered_on(runtime_env)
    }

    /// Converts window-space `point` into `target`'s local coordinate space.
    fn drop_info(target: &DropTarget<E>, point: Point) -> DropInfo {
        DropInfo::new(LayoutPoint::new(
            f64_as_f32(point.x - target.bounds.x0),
            f64_as_f32(point.y - target.bounds.y0),
        ))
    }

    fn sync_active_drag_hover(&mut self, point: kurbo::Point, env: &Environment) -> bool {
        let Some(active_drag) = self.hit_test.active_drag.as_ref() else {
            return false;
        };
        let payload = active_drag.payload.clone();
        let previous_key = active_drag.hovered_target;
        let current_target = self
            .hit_test
            .topmost_drop_target_index_at_point(point, &payload)
            .map(|index| self.hit_test.drop_targets[index].clone());
        let current_key = current_target.as_ref().map(|target| target.key);
        if previous_key == current_key {
            return false;
        }

        let previous_target = previous_key.and_then(|key| self.hit_test.drop_target_with_key(key));
        if let Some(active_drag) = self.hit_test.active_drag.as_mut() {
            active_drag.hovered_target = current_key;
        }

        let exit_changed = if let Some(target) = previous_target {
            let action_env = Self::drop_target_env(&target, env);
            target.destination.borrow_mut().exit(&action_env);
            Self::mark_owner(&target.owner, Dirty::LAYOUT);
            true
        } else {
            previous_key.is_some() || current_key.is_some()
        };
        if let Some(target) = current_target {
            let action_env = Self::drop_target_env(&target, env);
            target
                .destination
                .borrow_mut()
                .enter(Self::drop_info(&target, point), &action_env);
            Self::mark_owner(&target.owner, Dirty::LAYOUT);
            true
        } else {
            exit_changed
        }
    }

    fn begin_or_update_drag(
        &mut self,
        payload: DragPayload,
        point: kurbo::Point,
        env: &Environment,
    ) -> bool {
        if let Some(active_drag) = self.hit_test.active_drag.as_mut() {
            active_drag.payload = payload;
        } else {
            self.hit_test.active_drag = Some(ActiveDrag {
                payload,
                hovered_target: None,
            });
        }
        self.sync_active_drag_hover(point, env)
    }

    fn finish_active_drag(&mut self, point: kurbo::Point, env: &Environment) -> bool {
        let Some(active_drag) = self.hit_test.active_drag.take() else {
            return false;
        };
        let drop_target = self
            .hit_test
            .topmost_drop_target_index_at_point(point, &active_drag.payload)
            .map(|index| self.hit_test.drop_targets[index].clone());
        let exit_target = active_drag
            .hovered_target
            .and_then(|key| self.hit_test.drop_target_with_key(key));

        let delivered = if let Some(target) = drop_target {
            let action_env = Self::drop_target_env(&target, env);
            target.destination.borrow_mut().deliver(
                active_drag.payload,
                Self::drop_info(&target, point),
                &action_env,
            );
            Self::mark_owner(&target.owner, Dirty::LAYOUT);
            true
        } else {
            false
        };
        if let Some(target) = exit_target {
            let action_env = Self::drop_target_env(&target, env);
            target.destination.borrow_mut().exit(&action_env);
            Self::mark_owner(&target.owner, Dirty::LAYOUT);
            true
        } else {
            delivered
        }
    }

    fn cancel_active_drag(&mut self, env: &Environment) -> bool {
        self.hit_test.os_file_drag = None;
        let Some(active_drag) = self.hit_test.active_drag.take() else {
            return false;
        };
        let exit_target = active_drag
            .hovered_target
            .and_then(|key| self.hit_test.drop_target_with_key(key));
        if let Some(target) = exit_target {
            let action_env = Self::drop_target_env(&target, env);
            target.destination.borrow_mut().exit(&action_env);
            Self::mark_owner(&target.owner, Dirty::LAYOUT);
            return true;
        }
        false
    }

    /// The drag's collected files as a [`Files`] payload of `file://` URLs.
    /// `Url::from_file_path` is infallible on any bytes, so non-UTF-8 paths
    /// cannot panic here.
    fn os_file_payload(paths: &[PathBuf]) -> DragPayload {
        DragPayload::new(Files::new(paths.iter().map(Url::from_file_path)))
    }

    /// Appends `path` to the drag's collected files if it is not already
    /// there — winit reports every file of a drag twice, once as
    /// `HoveredFile` and again as `DroppedFile`, so a naive append would
    /// deliver each URL twice.
    fn collect_os_file_drag_path(&mut self, path: PathBuf) -> &mut OsFileDrag {
        let state = self
            .hit_test
            .os_file_drag
            .get_or_insert_with(|| OsFileDrag {
                paths: Vec::new(),
                phase: OsFileDragPhase::Hovering,
            });
        if !state.paths.contains(&path) {
            state.paths.push(path);
        }
        state
    }

    /// The pointer position the host reported to the runner outside the
    /// input-event stream.
    ///
    /// OS file events carry no coordinates, and a platform may keep cursor
    /// events out of the stream entirely while an external drag owns the
    /// pointer, so the runner seeds the drag's position with the host's live
    /// answer before dispatching them (water-rs/hydrolysis#127).
    pub fn note_pointer_position(&mut self, x: f32, y: f32) {
        self.hit_test.pointer_position = Some(kurbo::Point::new(f64::from(x), f64::from(y)));
    }

    /// A file of an OS drag hovered the window (winit `HoveredFile`, one
    /// event per file). The path joins the drag's collected files and the
    /// [`Files`] payload is rebuilt over all of them, so a destination that
    /// accepts [`Files`] sees the hover and one that does not is never
    /// entered.
    ///
    /// winit's file events carry no position; the hover resolves at the last
    /// position the window saw (`hit_test.pointer_position`), which the
    /// runner refreshes from the host's live answer before dispatching the
    /// event — see [`Self::note_pointer_position`].
    pub fn handle_file_hovered(&mut self, path: PathBuf, env: &Environment) -> bool {
        self.registries();
        let payload = {
            let state = self.collect_os_file_drag_path(path);
            Self::os_file_payload(&state.paths)
        };
        let Some(point) = self.hit_test.pointer_position else {
            self.hit_test.active_drag = Some(ActiveDrag {
                payload,
                hovered_target: None,
            });
            return false;
        };
        self.begin_or_update_drag(payload, point, env)
    }

    /// A file of an OS drag was dropped on the window (winit `DroppedFile`,
    /// one event per file). The path joins the drag's collected files; the
    /// drop itself is delivered once by [`Self::finish_os_file_drop`], at the
    /// end of the first drain that adds no more files.
    pub fn handle_file_dropped(&mut self, path: PathBuf) {
        self.registries();
        let state = self.collect_os_file_drag_path(path);
        state.phase = OsFileDragPhase::Dropping {
            collected_this_drain: true,
        };
    }

    /// Whether an OS file drop is collecting files and owes the runner one
    /// more drain to deliver it — the runner turns this into a scheduled
    /// follow-up pump so the drop lands even if no further input arrives.
    pub(crate) fn os_file_drop_pending(&self) -> bool {
        matches!(
            self.hit_test.os_file_drag.as_ref().map(|drag| &drag.phase),
            Some(OsFileDragPhase::Dropping { .. })
        )
    }

    /// Ends an OS file drag's drop if one has fully landed.
    ///
    /// winit emits no drop-end event — only `DroppedFile` per file — so a
    /// drop ends with the first drain that adds no file. That is sound
    /// because every backend emits a drop's whole file set inside a single
    /// platform callback, which lands entirely within one drain: on X11 the
    /// `XdndDrop` handler loops `for path in path_list` emitting one
    /// `DroppedFile` each (winit 0.30.13
    /// `platform_impl/linux/x11/event_processor.rs`), on macOS
    /// `performDragOperation:` queues every file at once
    /// (`platform_impl/macos/window_delegate.rs`), and on Windows
    /// `IDropTarget::Drop` iterates the HDROP's files in one call
    /// (`platform_impl/windows/drop_handler.rs`). Keeping the collection on
    /// the drag rather than the batch means a set that does straddle drains
    /// still delivers once, with every file it carried.
    ///
    /// The drain that ends a drop only exists because the runner asked for
    /// it: when this leaves the drag [`OsFileDragPhase::Dropping`], the
    /// caller requests one follow-up pump through
    /// `PlatformWindow::request_redraw` — the same wake a signal change
    /// triggers — so the drop lands even if no further input ever arrives.
    ///
    /// The drop resolves at the last position the window saw — refreshed by
    /// the runner's platform query before the file events were dispatched,
    /// see [`Self::note_pointer_position`]; if the pointer was never
    /// observed entering, the drop is discarded with an error — never
    /// silently.
    pub fn finish_os_file_drop(&mut self, env: &Environment) -> bool {
        let Some(state) = self.hit_test.os_file_drag.as_mut() else {
            return false;
        };
        match state.phase {
            OsFileDragPhase::Hovering => return false,
            OsFileDragPhase::Dropping {
                collected_this_drain: true,
            } => {
                // This drain just collected files — a drop may still be
                // landing; the runner schedules the follow-up drain that
                // delivers it.
                state.phase = OsFileDragPhase::Dropping {
                    collected_this_drain: false,
                };
                return false;
            }
            OsFileDragPhase::Dropping {
                collected_this_drain: false,
            } => {}
        }
        let state = self
            .hit_test
            .os_file_drag
            .take()
            .expect("os_file_drag presence checked above");
        let payload = Self::os_file_payload(&state.paths);
        match self.hit_test.active_drag.as_mut() {
            Some(active_drag) => active_drag.payload = payload,
            None => {
                self.hit_test.active_drag = Some(ActiveDrag {
                    payload,
                    hovered_target: None,
                });
            }
        }
        let Some(point) = self.hit_test.pointer_position else {
            tracing::error!(
                target: "waterui::hydrolysis::input",
                paths = ?state.paths,
                "OS file drop discarded: no pointer position has ever been reported"
            );
            return self.cancel_active_drag(env);
        };
        self.finish_active_drag(point, env)
    }

    /// An OS file drag left the window or ended without a drop (winit
    /// `HoveredFileCancelled`).
    pub fn handle_file_hover_cancelled(&mut self, env: &Environment) -> bool {
        self.registries();
        self.hit_test.os_file_drag = None;
        self.cancel_active_drag(env)
    }

    pub(crate) fn sync_active_pointer_drag_target_after_layout(
        &mut self,
        pointer: Option<kurbo::Point>,
    ) {
        let Some(active) = self.hit_test.active_pointer_drag_target.as_ref() else {
            return;
        };
        let alive = self
            .hit_test
            .pointer_targets
            .iter()
            .any(|target| Rc::ptr_eq(&target.action, active));
        if alive {
            return;
        }
        if let Some((depth, order)) = self.hit_test.active_pointer_drag_signature
            && let Some(target) = self.hit_test.pointer_targets.iter().find(|target| {
                target.captures_drag && target.depth == depth && target.order == order
            })
        {
            self.hit_test.active_pointer_drag_target = Some(Rc::clone(&target.action));
            self.hit_test.active_pointer_drag_owner = target.owner.clone();
            self.hit_test.active_pointer_drag_dirty = Some(target.action_dirty);
            self.hit_test.active_pointer_drag_key =
                target.press_slot.as_ref().map(|slot| slot.key.clone());
            return;
        }
        let Some(point) = pointer else {
            let ended_drag = self.take_active_pointer_drag();
            self.clear_drag_flag_for_key(ended_drag.as_ref());
            self.clear_scrollbar_drag();
            return;
        };
        let mut indices: Vec<usize> = self
            .hit_test
            .pointer_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.captures_drag && target.bounds.contains(point))
            .map(|(index, _)| index)
            .collect();
        indices.sort_unstable_by(|left, right| {
            let left_target = &self.hit_test.pointer_targets[*left];
            let right_target = &self.hit_test.pointer_targets[*right];
            Self::target_hit_priority(right_target.depth, right_target.order, *right).cmp(
                &Self::target_hit_priority(left_target.depth, left_target.order, *left),
            )
        });
        if let Some(index) = indices.first().copied() {
            let target = &self.hit_test.pointer_targets[index];
            let next_key = target.press_slot.as_ref().map(|slot| slot.key.clone());
            let prev_key =
                core::mem::replace(&mut self.hit_test.active_pointer_drag_key, next_key.clone());
            self.hit_test.active_pointer_drag_target = Some(Rc::clone(&target.action));
            self.hit_test.active_pointer_drag_signature = Some((target.depth, target.order));
            self.hit_test.active_pointer_drag_owner = target.owner.clone();
            self.hit_test.active_pointer_drag_dirty = Some(target.action_dirty);
            if prev_key != next_key {
                self.clear_drag_flag_for_key(prev_key.as_ref());
            }
        } else {
            let ended_drag = self.take_active_pointer_drag();
            self.clear_drag_flag_for_key(ended_drag.as_ref());
            self.clear_scrollbar_drag();
        }
    }
}

/// The gesture engine's button vocabulary is a subset of the platform's:
/// `Other(u16)` has no counterpart and stays unrouted
/// (water-rs/waterui#1290).
const fn gesture_button(button: PointerButton) -> Option<WuiPointerButton> {
    Some(match button {
        PointerButton::Primary => WuiPointerButton::Primary,
        PointerButton::Secondary => WuiPointerButton::Secondary,
        PointerButton::Middle => WuiPointerButton::Middle,
        PointerButton::Back => WuiPointerButton::Back,
        PointerButton::Forward => WuiPointerButton::Forward,
        PointerButton::Other(_) => return None,
    })
}

impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    /// Dispatches a mouse-origin press at (`x`, `y`) and reports whether the
    /// hit consumed it.
    ///
    /// # Panics
    /// Panics on an internal ordering or arithmetic inconsistency.
    pub fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        button: PointerButton,
        env: &Environment,
    ) -> bool {
        self.registries();
        self.handle_pointer_down_with_source(0, PointerKind::Mouse, x, y, button, env)
    }

    /// Dispatches a press from an arbitrary pointer source (`pointer_id`,
    /// `pointer_kind`) and reports whether the hit consumed it.
    ///
    /// # Panics
    /// Panics on an internal ordering or arithmetic inconsistency.
    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    pub fn handle_pointer_down_with_source(
        &mut self,
        pointer_id: u64,
        pointer_kind: PointerKind,
        x: f32,
        y: f32,
        button: PointerButton,
        env: &Environment,
    ) -> bool {
        self.registries();
        if self
            .hit_test
            .active_pointer
            .is_some_and(|active| active != (pointer_id, pointer_kind))
        {
            return false;
        }
        self.hit_test.active_pointer = Some((pointer_id, pointer_kind));
        self.hit_test.active_pointer_button = Some(button);
        self.hit_test.window_drag_requested = false;
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        self.hit_test.pointer_position = Some(point);
        self.hit_test.pointer_press_origin = Some(point);
        let at = self.frame_instant();
        if pointer_kind == PointerKind::Touch {
            self.arm_touch_scroll(point, button, at);
        }
        let mut refresh_requested = false;
        let mut visual_changed = false;
        let ended_drag = self.take_active_pointer_drag();
        visual_changed |= self.clear_scrollbar_drag();
        self.cancel_tracked_press();
        self.hit_test.active_pointer_target = None;
        self.hit_test.pending_pointer_press = None;
        #[cfg(feature = "menu")]
        {
            self.hit_test.pending_context_menu_hold = None;
        }
        self.hit_test.active_press_bounds = None;
        self.hit_test.active_press_origin = None;
        self.hit_test.pointer_press_origin = None;
        refresh_requested |= self.cancel_active_drag(env);
        let press_clear = self.hit_test.interaction.clear_all_presses(at);
        self.clear_drag_flag_for_key(ended_drag.as_ref());
        visual_changed |= press_clear.visual_changed;
        refresh_requested |= press_clear.chrome_changed;
        self.hit_test.interaction.mark_press_clear(&press_clear);
        // Observers hear the press before any target can claim it, and
        // whether one does or none.
        if button == PointerButton::Primary {
            refresh_requested |= self.observe_press(point, at);
        }
        {
            self.text_editing.active_text_selection_drag = None;
            #[cfg(feature = "menu")]
            {
                let overlay_hit = matches!(
                    self.text_editing.active_text_context_menu,
                    Some(ActiveTextContextMenu::Overlay { .. })
                );
                if overlay_hit {
                    let changed = self.handle_text_context_menu_overlay_pointer_down(point);
                    if changed || self.text_editing.active_text_context_menu.is_none() {
                        return visual_changed || changed;
                    }
                }
            }
        }
        // A press inside the open context-menu presentation — its drawn menu
        // or its accessory — belongs to the presentation's own targets: it
        // neither dismisses the menu nor opens a new one, because accessory
        // actions do not close the menu by themselves
        // (water-rs/waterui#1245).
        #[cfg(feature = "menu")]
        let in_context_menu_presentation = self.context_menu_presentation_contains(point);
        #[cfg(not(feature = "menu"))]
        let in_context_menu_presentation = false;
        #[cfg(feature = "menu")]
        if button != PointerButton::Secondary {
            self.dismiss_active_text_context_menu();
        }
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        if !in_context_menu_presentation {
            self.dismiss_active_popup_menu();
        }
        // Anchored overlays with `OutsideInteraction` dismissal write `false`
        // when the press lands outside them; the press still reaches its
        // target below, exactly like the menu dismissals above.
        self.dismiss_anchored_overlays_outside(point);
        let text_inputs = self.text_editing.text_input_targets.len();
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            button = ?button,
            pointer_targets = self.hit_test.pointer_targets.len(),
            text_inputs,
            gesture_targets = self.gesture_engine.target_count(),
            "pointer down begin"
        );

        let mut pointer_indices: Vec<usize> = self
            .hit_test
            .pointer_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.takes_press_at(point, pointer_kind))
            .map(|(index, _)| index)
            .collect();
        pointer_indices.sort_unstable_by(|left, right| {
            let left_target = &self.hit_test.pointer_targets[*left];
            let right_target = &self.hit_test.pointer_targets[*right];
            SemanticCore::<E>::target_hit_priority(right_target.depth, right_target.order, *right)
                .cmp(&SemanticCore::<E>::target_hit_priority(
                    left_target.depth,
                    left_target.order,
                    *left,
                ))
        });
        let focused = self
            .topmost_text_input_index_at_point(point)
            .filter(|index| {
                let target = &self.text_editing.text_input_targets[*index];
                !self.occluded_by_gesture_region(point, target.order, &target.owners)
            });
        let top_pointer_priority = pointer_indices.first().map(|index| {
            let target = &self.hit_test.pointer_targets[*index];
            SemanticCore::<E>::target_hit_priority(target.depth, target.order, *index)
        });
        let focused_priority = focused.map(|index| {
            let target = &self.text_editing.text_input_targets[index];
            SemanticCore::<E>::target_hit_priority(target.depth, target.order, index)
        });
        let focus_wins = matches!(
            (focused_priority, top_pointer_priority),
            (Some(focus_priority), Some(pointer_priority)) if focus_priority > pointer_priority
        ) || matches!((focused_priority, top_pointer_priority), (Some(_), None));

        // A secondary press a context menu will claim — one enclosing an
        // embedded surface, the focused text input's own menu, or the
        // topmost `.context_menu` region at the point — opens that menu
        // instead of arming recognizers (water-rs/waterui#1290).
        #[cfg(not(feature = "menu"))]
        let context_menu_claims_secondary = false;
        #[cfg(feature = "menu")]
        let context_menu_claims_secondary = button == PointerButton::Secondary
            && !in_context_menu_presentation
            && if let Some((_, surface, _)) =
                self.embedded_target_wins_at(point, top_pointer_priority, focused_priority)
            {
                let surface_bounds = surface.to_window_rect(kurbo::Rect::from_origin_size(
                    kurbo::Point::ORIGIN,
                    surface.local_bounds.size(),
                ));
                self.topmost_context_menu_target_enclosing(point, surface_bounds)
                    .is_some_and(|target| {
                        !popup_menu_nodes(
                            &target.items.snapshot(),
                            &target.env,
                            self.window_closable,
                        )
                        .is_empty()
                    })
            } else {
                (focus_wins && focused.is_some())
                    || self
                        .topmost_context_menu_target_at_point(point)
                        .is_some_and(|target| {
                            !popup_menu_nodes(
                                &target.items.snapshot(),
                                &target.env,
                                self.window_closable,
                            )
                            .is_empty()
                        })
            };
        // A fired gesture action is an activation, not a layout input: what it
        // writes reaches the frame through its readers' marks and live
        // operands, exactly as a tap action's does.
        if let Some(mapped) = gesture_button(button)
            && !context_menu_claims_secondary
        {
            let _fired = self.with_unoccluded_gesture_targets(point, |engine| {
                engine.handle_pointer_down(point, at, mapped, env)
            });
        }
        // A touch or pen primary press on a `.context_menu` region is a
        // pending press-and-hold, armed exactly where a secondary press
        // would resolve a menu: an embedded surface yields only to a menu
        // enclosing its window rect, anything else to the topmost region
        // containing the point. A held primary *mouse* button never arms —
        // the platforms bind the gesture to touch and pen only.
        #[cfg(feature = "menu")]
        if button == PointerButton::Primary
            && matches!(pointer_kind, PointerKind::Touch | PointerKind::Pen)
            && !in_context_menu_presentation
        {
            let menu_present = if let Some((_, surface, _)) =
                self.embedded_target_wins_at(point, top_pointer_priority, focused_priority)
            {
                let surface_bounds = surface.to_window_rect(kurbo::Rect::from_origin_size(
                    kurbo::Point::ORIGIN,
                    surface.local_bounds.size(),
                ));
                self.topmost_context_menu_target_enclosing(point, surface_bounds)
                    .is_some()
            } else {
                self.topmost_context_menu_target_at_point(point).is_some()
            };
            if menu_present {
                self.hit_test.pending_context_menu_hold = Some(PendingContextMenuHold {
                    point,
                    started_at: at,
                });
            }
        }
        if !in_context_menu_presentation
            && let Some((_index, target, local_position)) =
                self.embedded_target_wins_at(point, top_pointer_priority, focused_priority)
        {
            // A press on a surface focuses it through the keyboard-focus
            // machinery — the same path Tab traversal and `.focused(binding)`
            // take — not a parallel one: keyboard focus lands on the
            // surface's own interaction identity, which drives the
            // `Focus(true)`/`Focus(false)` sink transition.
            self.set_keyboard_focus(Some(target.interaction_key.clone()), false);
            self.set_focused_text_input(None);
            if button == PointerButton::Primary {
                self.hit_test.note_activation();
            }
            target.sink.pointer_move(local_position);
            // A secondary press still focuses the surface, but a context menu
            // enclosing it claims the button: the menu's actions act on the
            // focused surface, so the button itself is not delivered. A surface
            // with no enclosing menu, or whose menu has no items, receives the
            // secondary button as before.
            #[cfg(feature = "menu")]
            if button == PointerButton::Secondary {
                let surface_bounds = target.to_window_rect(kurbo::Rect::from_origin_size(
                    kurbo::Point::ORIGIN,
                    target.local_bounds.size(),
                ));
                if let Some(menu_target) =
                    self.topmost_context_menu_target_enclosing(point, surface_bounds)
                {
                    let mut items = popup_menu_nodes(
                        &menu_target.items.snapshot(),
                        &menu_target.env,
                        self.window_closable,
                    );
                    if !items.is_empty() {
                        // The debug inspect entry extends a menu, it does not
                        // create one — an empty `.context_menu` must behave
                        // the same in every build (water-rs/hydrolysis#188).
                        self.append_inspect_element_item(&mut items, point);
                        // The menu opens in the declaring view's environment
                        // layered over this dispatch's, so `.state(&value)`
                        // overlays reach the item actions.
                        let menu_env = menu_target.env.layered_on(env);
                        (menu_target.present)(
                            self,
                            items,
                            Some(&menu_target),
                            LayoutPoint::new(
                                crate::num_cast::f64_as_f32(point.x),
                                crate::num_cast::f64_as_f32(point.y),
                            ),
                            &menu_env,
                            false,
                        );
                        return true;
                    }
                }
            }
            let click_count = self.next_click_count(&target.interaction_key, button, point, at);
            target
                .sink
                .pointer_button(true, button, local_position, click_count);
            self.hit_test.active_embedded_target = Some(target);
            self.hit_test.active_embedded_click_count = click_count;
            return true;
        }
        if self.hit_test.focused_embedded_sink.is_some() {
            // The press landed off every surface: drop the surface's focus
            // through the shared path — its sink gets `Focus(false)` and the
            // surface's keyboard-focus slot clears with it.
            self.set_keyboard_focus(None, false);
        }
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            button = ?button,
            pointer_hits = ?pointer_indices,
            pointer_top_priority = ?top_pointer_priority,
            focused_candidate = ?focused,
            focused_priority = ?focused_priority,
            focus_wins,
            "pointer down candidates"
        );
        if focus_wins {
            if let Some(index) = focused {
                let key = self.text_editing.text_input_targets[index]
                    .interaction_key
                    .clone();
                self.set_keyboard_focus(Some(key), false);
            } else {
                self.set_keyboard_focus(None, false);
            }
            let mut changed = self.set_focused_text_input(focused);
            if let Some(index) = focused {
                match button {
                    PointerButton::Primary => {
                        self.hit_test.note_activation();
                        let click_count = self.next_text_selection_click_count(index, point, at);
                        if let Some((anchor, focus, gesture_changed)) =
                            self.apply_text_selection_click_gesture(index, point, click_count)
                        {
                            changed |= gesture_changed;
                            self.text_editing.active_text_selection_drag =
                                self.text_editing.key_at(index).cloned().map(|target| {
                                    ActiveTextSelectionDrag {
                                        target,
                                        click_count,
                                        anchor,
                                        focus,
                                    }
                                });
                        }
                    }
                    PointerButton::Secondary => {
                        let keep_selection = {
                            let target = &self.text_editing.text_input_targets[index];
                            let selection_index =
                                SemanticCore::text_selection_index_from_point(target, point);
                            let slot = target.selection.borrow();
                            selection_range_contains_index(&target.model, &slot, selection_index)
                        };
                        if !keep_selection {
                            changed |= self.update_text_selection_from_pointer(index, point, false);
                        }
                        #[cfg(feature = "menu")]
                        {
                            let show_context_menu =
                                self.text_editing.text_input_targets[index].show_context_menu;
                            changed |= show_context_menu(self, index, point, env);
                        }
                    }
                    _ => {}
                }
            }
            return refresh_requested || visual_changed || changed;
        }

        if button != PointerButton::Primary {
            #[cfg(feature = "menu")]
            if button == PointerButton::Secondary
                && !in_context_menu_presentation
                && let Some(menu_target) = self.topmost_context_menu_target_at_point(point)
            {
                let mut items = popup_menu_nodes(
                    &menu_target.items.snapshot(),
                    &menu_target.env,
                    self.window_closable,
                );
                if !items.is_empty() {
                    // The debug inspect entry extends a menu, it does not
                    // create one — an empty `.context_menu` must behave the
                    // same in every build (water-rs/hydrolysis#188).
                    self.append_inspect_element_item(&mut items, point);
                    if self.set_focused_text_input(focused) {
                        refresh_requested = true;
                    }
                    // Same inheritance as the embedded-surface arm: the
                    // declaring view's environment layers over this
                    // dispatch's.
                    let menu_env = menu_target.env.layered_on(env);
                    let changed = (menu_target.present)(
                        self,
                        items,
                        Some(&menu_target),
                        LayoutPoint::new(
                            crate::num_cast::f64_as_f32(point.x),
                            crate::num_cast::f64_as_f32(point.y),
                        ),
                        &menu_env,
                        false,
                    );
                    return refresh_requested || visual_changed || changed;
                }
            }
            if matches!(button, PointerButton::Other(_)) {
                if self.set_focused_text_input(focused) {
                    refresh_requested = true;
                }
                return refresh_requested || visual_changed;
            }
            // `Other` stays unrouted; a secondary press no menu claimed and
            // Middle/Back/Forward fall through to the pointer targets below
            // with the gesture engine already armed on the button.
        }

        for index in pointer_indices {
            let target = self.hit_test.pointer_targets[index].clone();
            if button != PointerButton::Primary && target.press_slot.is_some() {
                // Press slots are primary-only: a `Button` commits on a
                // primary release, never on a middle or secondary one
                // (water-rs/waterui#1290).
                continue;
            }
            if self.occluded_by_gesture_region(point, target.order, &target.owners) {
                // A gesture region painted above this target in a subtree it
                // does not belong to owns the press: hit-testing stops at the
                // topmost interactive target at the point, whichever engine
                // carries it. Regions enclosing the target (a wrapping
                // `.on_tap`) or nested inside it (claimed via
                // `gesture_claims_press`) are left to their own rules.
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    x,
                    y,
                    pointer_index = index,
                    bounds = ?target.bounds,
                    order = target.order,
                    "pointer target occluded by overlying gesture region"
                );
                continue;
            }
            if target.press_slot.is_some()
                && self
                    .hit_test
                    .gesture_regions
                    .iter()
                    .filter(|region| region.order > target.order && region.bounds.contains(point))
                    .max_by_key(|region| region.order)
                    .is_some_and(|region| Self::gesture_claims_press(region, &target))
            {
                // A gesture region nested inside this press's bounds claims
                // the sequence: the innermost interactive target under the
                // pointer wins. The recognizers were already activated above;
                // skip the commit so the press does not run, but still grant
                // the focus the press point earns — the claim takes the
                // activation, not the row the press sits in
                // (water-rs/hydrolysis#220).
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    x,
                    y,
                    pointer_index = index,
                    bounds = ?target.bounds,
                    order = target.order,
                    "nested gesture target claims press"
                );
                self.set_keyboard_focus_for_press(
                    target.press_slot.as_ref().map(|slot| slot.key.clone()),
                    point,
                );
                return refresh_requested || visual_changed;
            }
            let keyboard_key = target.press_slot.as_ref().map(|slot| slot.key.clone());
            self.set_keyboard_focus_for_press(keyboard_key, point);
            refresh_requested |= self.set_focused_text_input(None);
            if let Some(slot) = target.press_slot.as_ref() {
                let repaint = target
                    .interaction
                    .as_ref()
                    .map_or(Some(Dirty::PAINT), |handles| handles.repaint());
                let touch_delay = target
                    .interaction
                    .as_ref()
                    .map_or(Duration::ZERO, |handles| handles.touch_delay());
                let local_origin = target.to_local * point;
                if pointer_kind == PointerKind::Mouse || touch_delay.is_zero() {
                    self.hit_test
                        .interaction
                        .begin_press(slot, point, Some(local_origin), at);
                    // An engine-realized chrome's press is live operands only.
                    visual_changed |= repaint.is_some();
                } else {
                    self.hit_test.pending_pointer_press = Some(PendingPointerPress {
                        slot: slot.clone(),
                        origin: point,
                        local_origin,
                        starts_at: at
                            .checked_add(touch_delay)
                            .expect("hydrolysis pointer press start time overflow"),
                        repaint,
                    });
                }
                self.hit_test.active_press_bounds = Some(target.bounds);
                self.hit_test.active_press_origin = Some(point);
                if let Some(bits) = repaint.filter(|_| visual_changed) {
                    SemanticCore::mark_owner(&target.owner, bits);
                    refresh_requested |= bits == Dirty::LAYOUT;
                }
            }
            tracing::trace!(
                target: "waterui::hydrolysis::input",
                x,
                y,
                pointer_index = index,
                captures_drag = target.captures_drag,
                bounds = ?target.bounds,
                order = target.order,
                "dispatch pointer target"
            );
            if target.captures_drag {
                let changed = (target.action.borrow_mut())(self, point, env);
                if changed {
                    SemanticCore::mark_owner(&target.owner, target.action_dirty);
                    refresh_requested = true;
                }
                self.hit_test.active_pointer_drag_target = Some(Rc::clone(&target.action));
                self.hit_test.active_pointer_drag_signature = Some((target.depth, target.order));
                self.hit_test.active_pointer_drag_owner = target.owner;
                self.hit_test.active_pointer_drag_dirty = Some(target.action_dirty);
                self.hit_test.active_pointer_drag_key =
                    target.press_slot.as_ref().map(|slot| slot.key.clone());
                return refresh_requested || visual_changed || changed;
            }
            if target.press_slot.is_some() {
                // Material controls commit on release, not on pointer-down. Keep
                // the topmost opaque target captured so a release inside its
                // bounds activates it exactly once; a release outside cancels.
                if let Some(track) = target.track.as_ref() {
                    (track.borrow_mut())(Track::Begin(target.to_local * point));
                }
                self.hit_test.active_pointer_target = Some(target);
                return refresh_requested || visual_changed;
            }
            let changed = (target.action.borrow_mut())(self, point, env);
            if changed {
                SemanticCore::mark_owner(&target.owner, target.action_dirty);
                refresh_requested = true;
            }
            // Slot-less utility targets stay transparent when unhandled,
            // allowing an overlapping target beneath them to receive the event.
            if !changed {
                continue;
            }
            tracing::trace!(
                target: "waterui::hydrolysis::input",
                x,
                y,
                pointer_index = index,
                captures_drag = target.captures_drag,
                order = target.order,
                "pointer target handled event"
            );
            return refresh_requested || visual_changed || changed;
        }
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            focused_candidate = ?focused,
            "pointer down text-input fallback"
        );
        if self.set_focused_text_input(focused) {
            refresh_requested = true;
        }
        self.set_keyboard_focus(None, false);
        if button == PointerButton::Primary
            && !self.has_unoccluded_gesture_region_at(point)
            && self.has_window_drag_region_at(point)
        {
            self.hit_test.window_drag_requested = true;
        }
        refresh_requested || visual_changed
    }

    fn has_unoccluded_gesture_region_at(&self, point: kurbo::Point) -> bool {
        let cutoff = self
            .hit_test
            .gesture_occluders
            .iter()
            .filter(|(bounds, _)| bounds.contains(point))
            .map(|(_, order)| *order)
            .max();
        self.hit_test
            .gesture_regions
            .iter()
            .any(|region| region.bounds.contains(point) && cutoff.is_none_or(|c| region.order > c))
    }

    fn has_window_drag_region_at(&self, point: kurbo::Point) -> bool {
        let modal_shield = self.modal_shield_active();
        let cutoff = self
            .hit_test
            .gesture_occluders
            .iter()
            .filter(|(bounds, _)| bounds.contains(point))
            .map(|(_, order)| *order)
            .max();
        self.hit_test.window_drag_regions.iter().any(|region| {
            region.bounds.contains(point)
                && (!modal_shield || region.modal)
                && cutoff.is_none_or(|c| region.order > c)
        })
    }

    /// Consumes whether the latest unclaimed primary pointer press landed
    /// inside an active `.window_drag_region()`.
    pub fn take_window_drag_requested(&mut self) -> bool {
        core::mem::take(&mut self.hit_test.window_drag_requested)
    }

    /// Tells every observer whose bounds contain `point` that a press
    /// landed, at its local point; returns whether a press marked an owner
    /// for a re-render. The press ends with every press, through
    /// [`InteractionEngine::clear_all_presses`]. Observers are outside
    /// dispatch: nothing here decides which target receives the press.
    fn observe_press(&mut self, point: kurbo::Point, at: Instant) -> bool {
        let mut refresh = false;
        let hit_test = &mut self.hit_test;
        for observer in &hit_test.pointer_observers {
            if !observer.bounds.contains(point) {
                continue;
            }
            hit_test.interaction.begin_press(
                &observer.slot,
                point,
                Some(observer.to_local * point),
                at,
            );
            if let Some(bits) = observer.handles.repaint() {
                SemanticCore::mark_owner(&observer.owner, bits);
                refresh |= bits == Dirty::LAYOUT;
            }
        }
        refresh
    }

    /// Moves the press point of the active pointer target and every observer a
    /// press is on to `point`'s local position, wherever the pointer has moved.
    fn observe_press_move(&self, point: Point, at: Instant) {
        let active_handles = self
            .hit_test
            .active_pointer_target
            .as_ref()
            .and_then(|target| {
                let handles = target.interaction.as_ref()?;
                if handles.pressing() {
                    handles.move_press(target.to_local * point, at);
                }
                Some(handles)
            });
        for observer in &self.hit_test.pointer_observers {
            if active_handles.is_some_and(|active| Rc::ptr_eq(active, &observer.handles)) {
                continue;
            }
            if observer.handles.pressing() {
                observer.handles.move_press(observer.to_local * point, at);
            }
        }
    }

    /// `region` claims `press` when the press's owning view is a strict
    /// ancestor of the region's owner — a gesture or tap registered by a
    /// descendant of the view the press belongs to takes the sequence
    /// (water-rs/hydrolysis#175). A handler attached to the press's own view
    /// lands on the region's own owner — the same node, not a descendant — so
    /// the press commits alongside it, as it does today.
    fn gesture_claims_press(region: &GestureRegion, press: &PointerTarget<E>) -> bool {
        press.owners.last().is_some_and(|owner| {
            region.owners.last() != Some(owner) && region.owners.contains(owner)
        })
    }

    /// Handles a pointer release at `(x`, `y)`; returns whether anything consumed it.
    pub fn handle_pointer_up(
        &mut self,
        x: f32,
        y: f32,
        button: PointerButton,
        env: &Environment,
    ) -> bool {
        self.registries();
        self.handle_pointer_up_with_source(0, PointerKind::Mouse, x, y, button, env)
    }

    /// Handles a pointer release with the pointer's id, kind and button.
    pub fn handle_pointer_up_with_source(
        &mut self,
        pointer_id: u64,
        pointer_kind: PointerKind,
        x: f32,
        y: f32,
        button: PointerButton,
        env: &Environment,
    ) -> bool {
        self.registries();
        if self.hit_test.active_pointer != Some((pointer_id, pointer_kind)) {
            return false;
        }
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        if let Some(target) = self.hit_test.active_embedded_target.take() {
            let position = target.local_position_unclamped(point);
            target.sink.pointer_move(position);
            target.sink.pointer_button(
                false,
                button,
                position,
                self.hit_test.active_embedded_click_count,
            );
            self.hit_test.active_pointer = None;
            self.hit_test.active_pointer_button = None;
            let at = self.frame_instant();
            self.abandon_touch_scroll(at);
            return true;
        }
        let at = self.frame_instant();
        // Order matters: the move can arm `pending_pointer_press` for this same
        // release, so it runs before the pending press is drained.
        #[allow(clippy::useless_let_if_seq)]
        let mut changed = self.handle_pointer_move_inner(x, y, env, pointer_kind);
        if pointer_kind == PointerKind::Touch {
            changed |= self.finish_touch_scroll(at);
        }
        if let Some(pending) = self.hit_test.pending_pointer_press.take() {
            self.hit_test.interaction.begin_press(
                &pending.slot,
                pending.origin,
                Some(pending.local_origin),
                at,
            );
            if let Some(bits) = pending.repaint {
                self.mark_key_owner(&pending.slot.key, bits);
                changed = true;
            }
        }
        if let Some(target) = self.hit_test.active_pointer_target.take() {
            target.release(self, point, env);
        }
        let drop_changed = self.finish_active_drag(point, env);
        changed |= drop_changed;
        #[cfg(feature = "navigation")]
        {
            changed |=
                self.finish_interactive_navigation_pop(NavigationInteractivePopOutcome::ByProgress);
        }
        self.text_editing.active_text_selection_drag = None;
        let ended_drag = self.take_active_pointer_drag();
        changed |= self.clear_scrollbar_drag();
        self.hit_test.active_pointer_target = None;
        #[cfg(feature = "menu")]
        {
            self.hit_test.pending_context_menu_hold = None;
        }
        self.hit_test.active_press_bounds = None;
        self.hit_test.active_press_origin = None;
        self.hit_test.pointer_press_origin = None;
        self.hit_test.active_pointer = None;
        self.hit_test.active_pointer_button = None;
        let press_clear = self.hit_test.interaction.clear_all_presses(at);
        self.clear_drag_flag_for_key(ended_drag.as_ref());
        self.hit_test.interaction.mark_press_clear(&press_clear);
        changed |= press_clear.visual_changed || press_clear.chrome_changed;
        // A fired gesture action marks what it changed itself; it adds
        // nothing to the release's `changed`.
        let gesture_fired = gesture_button(button).is_some_and(|mapped| {
            self.gesture_engine
                .handle_pointer_up(point, at, mapped, env)
        });
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            changed,
            gesture_fired,
            "pointer up handled"
        );
        changed
    }

    /// Handles a pointer move to `(x, y)`; returns whether anything consumed it.
    pub fn handle_pointer_move(&mut self, x: f32, y: f32, env: &Environment) -> bool {
        self.registries();
        self.handle_pointer_move_with_source(0, PointerKind::Mouse, x, y, env)
    }

    /// Handles a pointer move with the pointer's id and kind.
    pub fn handle_pointer_move_with_source(
        &mut self,
        pointer_id: u64,
        pointer_kind: PointerKind,
        x: f32,
        y: f32,
        env: &Environment,
    ) -> bool {
        self.registries();
        if self
            .hit_test
            .active_pointer
            .is_some_and(|active| active != (pointer_id, pointer_kind))
        {
            return false;
        }
        // A waiting touch press survives a move within its slot's slop of
        // where it landed; a farther move cancels it, so a scroll that
        // starts under the finger never shows or activates it.
        // A tracked press owns its movement, so a drag never cancels it.
        if pointer_kind != PointerKind::Mouse
            && self
                .hit_test
                .active_pointer_target
                .as_ref()
                .is_none_or(|target| target.track.is_none())
            && self
                .hit_test
                .pending_pointer_press
                .as_ref()
                .is_some_and(|pending| {
                    let moved = kurbo::Point::new(f64::from(x), f64::from(y)) - pending.origin;
                    moved.hypot() > pending.slot.slop
                })
        {
            self.hit_test.pending_pointer_press = None;
            self.cancel_tracked_press();
            self.hit_test.active_pointer_target = None;
            self.hit_test.active_press_bounds = None;
            self.hit_test.active_press_origin = None;
        }
        self.handle_pointer_move_inner(x, y, env, pointer_kind)
    }

    fn handle_pointer_move_inner(
        &mut self,
        x: f32,
        y: f32,
        env: &Environment,
        pointer_kind: PointerKind,
    ) -> bool {
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        self.hit_test.pointer_position = Some(point);
        let at = self.frame_instant();
        // A claimed touch-drag scroll owns the sequence: the move drives
        // its one-to-one tracking and nothing else sees it.
        if pointer_kind == PointerKind::Touch && self.handle_touch_scroll_move(point, at, env) {
            return true;
        }
        // The hold dies when the press leaves the recognizer's slop — the
        // same move check `LongPressDetector` applies.
        #[cfg(feature = "menu")]
        if let Some(hold) = self.hit_test.pending_context_menu_hold
            && (point.x - hold.point.x).hypot(point.y - hold.point.y) > LONG_PRESS_SLOP
        {
            #[cfg(feature = "menu")]
            {
                self.hit_test.pending_context_menu_hold = None;
            }
        }
        // Same first look the press path gives: an active recognizer
        // receives the move before any embedded surface can claim it, so a
        // gesture in flight is not starved by whatever sits under the pointer.
        let move_button = self
            .hit_test
            .active_pointer_button
            .and_then(gesture_button)
            .unwrap_or(WuiPointerButton::Primary);
        // A drag tracking the pointer fires its action every move; what the
        // action writes marks its own readers or moves live operands, so a
        // fired action alone asks for no refresh.
        let gesture_fired = self
            .gesture_engine
            .handle_pointer_move(point, at, move_button, env);
        if self.handle_embedded_pointer_move(point) {
            return true;
        }
        let mut refresh_requested = false;
        let mut drag_changed = false;
        if let Some(index) = self.text_editing.selection_drag_index() {
            let text_drag_changed = self.update_text_selection_drag(index, point);
            drag_changed |= text_drag_changed;
            refresh_requested |= text_drag_changed;
        }
        if let Some(target) = self.hit_test.active_pointer_target.as_ref()
            && let Some(track) = target.track.clone()
        {
            (track.borrow_mut())(Track::Move(target.to_local * point, at));
        }
        self.observe_press_move(point, at);
        if let Some(action) = self.hit_test.active_pointer_drag_target.clone() {
            let pointer_drag_changed = (action.borrow_mut())(self, point, env);
            if pointer_drag_changed {
                let owner = self.hit_test.active_pointer_drag_owner.clone();
                let bits = self
                    .hit_test
                    .active_pointer_drag_dirty
                    .unwrap_or(Dirty::LAYOUT);
                SemanticCore::mark_owner(&owner, bits);
            }
            drag_changed |= pointer_drag_changed;
            refresh_requested |= pointer_drag_changed;
        }
        // An OS file drag has no pointer target driving it — its hover sync
        // happens here. For an in-app drag this repeats the sync the
        // drag-target action just ran, a no-op while the target is unchanged.
        let drag_hover_changed = self.sync_active_drag_hover(point, env);
        drag_changed |= drag_hover_changed;
        refresh_requested |= drag_hover_changed;
        let hover = if pointer_kind == PointerKind::Mouse {
            self.hit_test.sync_hover_targets(Some(point), env, true, at)
        } else {
            HoverSync::default()
        };
        refresh_requested |= hover.handler_changed;
        self.hit_test.interaction.mark_hover_sync(&hover);
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            changed = refresh_requested,
            drag_changed,
            gesture_fired,
            hover_visual = hover.visual_changed,
            dragging = self.hit_test.active_pointer_drag_target.is_some(),
            gesture_active = self.gesture_engine.has_active_recognizer(),
            "pointer move handled"
        );
        refresh_requested || hover.visual_changed
    }

    /// Re-runs hover for the pointer's current position; returns whether hover state changed.
    pub fn sync_pointer_hover_state(&mut self, x: f32, y: f32, env: &Environment) -> bool {
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        let at = self.frame_instant();
        let hover = self
            .hit_test
            .sync_hover_targets(Some(point), env, false, at);
        let changed = hover.handler_changed;
        self.hit_test.interaction.mark_hover_sync(&hover);
        tracing::trace!(
            target: "waterui::hydrolysis::input",
            x,
            y,
            changed,
            dragging = self.hit_test.active_pointer_drag_target.is_some(),
            gesture_active = self.gesture_engine.has_active_recognizer(),
            "pointer hover sync handled"
        );
        changed
    }
}

/// One stop in keyboard-focus traversal — the semantic node plus the
/// interaction identities it resolves to. `key` is `None` for a focusable
/// node that never registered a pointer target, which only happens when the
/// accessibility feature is off or the widget is pointer-inert.
struct KeyboardFocusCandidate {
    key: Option<InteractionKey>,
    #[cfg(feature = "accessibility")]
    node: AccessibilityNodeId,
    text_input: Option<usize>,
    /// The candidate's index in `embedded_input_targets`, when it names an
    /// input surface — the keyboard-focus slot such a surface occupies.
    embedded: Option<usize>,
    /// Emission order — the candidate's slot in the sequence traversal
    /// walks. The accessibility flavour counts the emitted node tree; the
    /// pointer/text-input flavour sorts by it.
    order: usize,
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// The accessibility node `key` emitted this frame, when the widget
    /// stamped a focus link or owns a text-input target.
    ///
    /// `interaction_nodes` is cleared at `reset_scene`, so the map only ever
    /// holds this flush's links — a key whose widget emitted no node resolves
    /// to `None` here rather than to the id a previous flush registered.
    #[cfg(feature = "accessibility")]
    pub(crate) fn focus_node_for_key(&self, key: &InteractionKey) -> Option<AccessibilityNodeId> {
        let candidate = self.accessibility.interaction_nodes.get(key).copied();
        let candidate = candidate.or_else(|| {
            self.text_editing
                .text_input_targets
                .iter()
                .find(|target| &target.interaction_key == key)
                .and_then(|target| target.accessibility_node_id)
        });
        candidate.or_else(|| {
            self.hit_test
                .embedded_input_targets
                .iter()
                .find(|target| &target.interaction_key == key)
                .and_then(|target| target.accessibility_node_id)
        })
    }

    /// The interaction identity behind `node` — the press slot, text-input
    /// target or embedded surface the widget linked its emitted node to.
    /// Linked keys that carry no live machinery this frame do not qualify:
    /// a list row's base identity exists so the subtree can resolve its
    /// node, while only the row's selection press can hold pointer-focus
    /// (water-rs/hydrolysis#220). A node linked only by such keys resolves
    /// to `None` — it still takes semantic focus, it simply has no
    /// interaction key for the pointer machinery to track.
    #[cfg(feature = "accessibility")]
    fn focus_key_for_node(&self, node: AccessibilityNodeId) -> Option<InteractionKey> {
        self.accessibility
            .interaction_nodes
            .iter()
            .filter(|(_, linked)| **linked == node)
            .map(|(key, _)| key.clone())
            .find(|key| {
                self.interaction_key_is_live(key)
                    // The semantic walk emits no pointer machinery to back a
                    // key — a key linked to a live node is live there, the
                    // same allowance `frame.rs` makes for focus liveness.
                    || (self.semantic_walk && self.emitted_node_is_live(node))
            })
            .or_else(|| {
                self.text_editing
                    .text_input_targets
                    .iter()
                    .find(|target| target.accessibility_node_id == Some(node))
                    .map(|target| target.interaction_key.clone())
            })
            .or_else(|| {
                self.hit_test
                    .embedded_input_targets
                    .iter()
                    .find(|target| target.accessibility_node_id == Some(node))
                    .map(|target| target.interaction_key.clone())
            })
    }

    /// Whether the modal shield is up this frame: an active
    /// `ModalInteraction` scope was emitted, or modal-flagged machinery
    /// exists. While it is up only modal targets answer input.
    pub(crate) fn modal_shield_active(&self) -> bool {
        self.hit_test.modal_interaction.is_some()
            || self
                .hit_test
                .pointer_targets
                .iter()
                .any(|target| target.modal)
            || self
                .text_editing
                .text_input_targets
                .iter()
                .any(|target| target.modal)
            || self
                .hit_test
                .embedded_input_targets
                .iter()
                .any(|target| target.modal)
    }

    /// Whether `key` is backed by input machinery emitted this frame — a
    /// press slot, a text-input target or an embedded surface — under the
    /// modal shield's rule: while a modal scope is up only modal targets
    /// count. The single definition both `focus_key_for_node` and the
    /// post-flush liveness pass share (water-rs/hydrolysis#220).
    pub(crate) fn interaction_key_is_live(&self, key: &InteractionKey) -> bool {
        let modal_active = self.modal_shield_active();
        self.hit_test.pointer_targets.iter().any(|target| {
            (!modal_active || target.modal)
                && target
                    .press_slot
                    .as_ref()
                    .is_some_and(|slot| &slot.key == key)
        }) || self
            .text_editing
            .text_input_targets
            .iter()
            .any(|target| (!modal_active || target.modal) && &target.interaction_key == key)
            || self.hit_test.embedded_input_targets.iter().any(|target| {
                self.embedded_target_is_modal_live(target) && &target.interaction_key == key
            })
    }

    /// Moves keyboard focus to `node` — the semantic-tree identity every
    /// focus path converges on. The pointer machinery's `InteractionKey` is
    /// resolved from it where the widget linked one, so a focusable node
    /// needs no pointer target to take keyboard focus.
    ///
    /// The caret follows the semantic focus only onto a text input:
    /// landing on a text node focuses it for editing, while landing on a
    /// non-text node (or none) leaves the caret where it is — UI focus is
    /// independent of the tree's focus. Moves that carry keyboard focus —
    /// traversal and pointer presses — end editing on a non-text target
    /// through their own `set_focused_text_input` call (#95).
    #[cfg(feature = "accessibility")]
    pub(crate) fn set_keyboard_focus_node(
        &mut self,
        node: Option<AccessibilityNodeId>,
        visible: bool,
    ) -> bool {
        let key = node.and_then(|node| self.focus_key_for_node(node));
        let text_input = node.and_then(|node| {
            self.text_editing
                .text_input_targets
                .iter()
                .position(|target| target.accessibility_node_id == Some(node))
        });
        let embedded = node.and_then(|node| self.embedded_index_for_node(node));
        let mut changed = self.set_keyboard_focus_impl(key, node, visible);
        changed |= self.hit_test.set_embedded_focus_index(embedded);
        if let Some(index) = text_input {
            changed |= self.set_focused_text_input(Some(index));
        }
        changed
    }

    /// The currently focused semantic node — `None` while window-level focus
    /// rests on the tree root.
    #[cfg(feature = "accessibility")]
    pub(crate) fn keyboard_focus_node(&self) -> Option<AccessibilityNodeId> {
        (self.accessibility.focus != ACCESSIBILITY_ROOT_NODE_ID).then_some(self.accessibility.focus)
    }

    /// Enter/Space on a focused control dispatches `Click` on key-down — the
    /// semantic runtime's keyboard contract. Rendered runtimes keep the
    /// [`KeyboardActivation::PressRelease`] default.
    #[cfg(feature = "accessibility")]
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) const fn use_semantic_keyboard_activation(&mut self) {
        self.hit_test.keyboard_activation = KeyboardActivation::Semantic;
    }

    /// This core is the semantic walk: it emits no pointer machinery, so
    /// the focus-liveness fallback may resolve a key through the semantic
    /// focus link. Rendered runtimes never call it — there a key backed by
    /// no target is dead even when a frame happens to emit no pointer
    /// targets at all.
    #[cfg(feature = "accessibility")]
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) const fn use_semantic_walk(&mut self) {
        self.semantic_walk = true;
    }

    /// Keyboard focus where a pointer press landed: the node the pressed
    /// target's key is linked to, or — when the key carries no node, as a
    /// bare `on_tap` press slot does — the innermost node under the press
    /// point that advertises `Focus`. A tap inside a `List` row then still
    /// focuses the row's `ListItem` node, so the arrow navigation
    /// `list_row_context` drives has a row to start from
    /// (water-rs/hydrolysis#220).
    // the parameter is a small Copy value taken by value for a uniform call-site signature
    #[allow(clippy::needless_pass_by_value)]
    pub(crate) fn set_keyboard_focus_for_press(
        &mut self,
        key: Option<InteractionKey>,
        point: kurbo::Point,
    ) -> bool {
        #[cfg(feature = "accessibility")]
        {
            let node = key
                .as_ref()
                .and_then(|key| self.focus_node_for_key(key))
                .or_else(|| {
                    // Only a press slot's key earns the point lookup: a
                    // slot-less utility target keeps clearing focus when it
                    // lands outside every focusable node, exactly as before.
                    key.is_some()
                        .then(|| {
                            self.accessibility.node_at_point_where(point, |node| {
                                node.supports_action(AccessibilityAction::Focus)
                                    && !node.is_hidden()
                                    && !node.is_disabled()
                            })
                        })
                        .flatten()
                });
            self.set_keyboard_focus_node(node, false)
        }
        #[cfg(not(feature = "accessibility"))]
        {
            let _ = point;
            self.set_keyboard_focus(key, false)
        }
    }

    pub(crate) fn set_keyboard_focus(
        &mut self,
        focus: Option<InteractionKey>,
        visible: bool,
    ) -> bool {
        #[cfg(feature = "accessibility")]
        let node = focus.as_ref().and_then(|key| self.focus_node_for_key(key));
        let text_input = focus.as_ref().and_then(|key| {
            self.text_editing
                .text_input_targets
                .iter()
                .position(|target| &target.interaction_key == key)
        });
        let embedded = focus
            .as_ref()
            .and_then(|key| self.embedded_index_for_key(key));
        let mut changed = self.set_keyboard_focus_impl(
            focus,
            #[cfg(feature = "accessibility")]
            node,
            visible,
        );
        changed |= self.hit_test.set_embedded_focus_index(embedded);
        // This setter claims the caret only for a text-input key. Ending
        // editing is the caller's decision — traversal and pointer presses
        // clear it through `set_focused_text_input(None)`.
        if let Some(index) = text_input {
            changed |= self.set_focused_text_input(Some(index));
        }
        changed
    }

    /// Marks both ends of a keyboard-focus move: the owner focus left drops
    /// its focus visuals, the one it reached takes them. An owner whose
    /// chrome is engine-realized takes the change as live operands instead
    /// (water-rs/waterui#1433).
    fn mark_focus_owners(
        &mut self,
        previous_focus: Option<InteractionKey>,
        visible: bool,
        #[cfg(feature = "accessibility")] node: Option<AccessibilityNodeId>,
    ) {
        // An owner whose chrome is engine-realized takes the change as live
        // operands instead (water-rs/waterui#1433).
        let left_owner = core::mem::take(&mut self.hit_test.keyboard_focus_owner);
        let mut arrived_live = false;
        if let Some(key) = self.hit_test.keyboard_focus.clone() {
            // A semantic-only focusable (the semantic runtime registers no
            // hit targets) is owned by the cell that emitted its node.
            let owner = self.try_key_owner(&key);
            #[cfg(feature = "accessibility")]
            let owner = owner.or_else(|| node.and_then(|node| self.live_node_owner(node)));
            let owner = owner
                .unwrap_or_else(|| panic!("hydrolysis renderer: focused key {key:?} has no owner"));
            let arrived_dirty = self.focus_dirty(&key, visible);
            arrived_live = arrived_dirty.is_none();
            if let Some(bits) = arrived_dirty {
                Self::mark_owner(&owner, bits);
            }
            self.hit_test.keyboard_focus_owner = owner;
        }
        // Focus that stayed on its key changed only visibility: the arriving
        // end above already handled the owner.
        let left_dirty = previous_focus
            .filter(|key| self.hit_test.keyboard_focus.as_ref() != Some(key))
            .map(|key| self.focus_dirty(&key, false));
        let left_live = left_dirty.as_ref().map_or(arrived_live, Option::is_none);
        if let Some(Some(bits)) = left_dirty {
            Self::mark_owner(&left_owner, bits);
        } else if !left_live {
            Self::mark_owner(&left_owner, Dirty::PAINT);
        }
    }

    /// Shows or hides focus on `key`'s engine-realized chrome and answers
    /// `None`; otherwise answers the mark the chrome's owner takes — the
    /// widget's declared `repaint` kind, `PAINT` when it registers no
    /// interaction handles: a recorded focus indicator repaints the owner's
    /// content and never moves its geometry (water-rs/waterui#2940).
    fn focus_dirty(&self, key: &InteractionKey, visible: bool) -> Option<Dirty> {
        self.hit_test
            .interaction
            .handles_for_key(key)
            .map_or(Some(Dirty::PAINT), |handles| {
                let bits = handles.repaint();
                if bits.is_none() {
                    handles.set_focus_visible(visible);
                }
                bits
            })
    }

    pub(crate) fn set_keyboard_focus_impl(
        &mut self,
        focus: Option<InteractionKey>,
        #[cfg(feature = "accessibility")] node: Option<AccessibilityNodeId>,
        visible: bool,
    ) -> bool {
        #[cfg(all(hydrolysis_hosted, hydrolysis_gpu))]
        if let Some(focus) = &focus {
            for (key, runtime) in self
                .hit_test
                .native_view_occlusions
                .iter()
                .map(|target| &target.hosted)
            {
                if key == focus {
                    runtime.content.request_focus();
                }
            }
        }
        let visible = focus.is_some() && visible;
        #[cfg(feature = "accessibility")]
        let node_changed = self.accessibility.focus != node.unwrap_or(ACCESSIBILITY_ROOT_NODE_ID);
        #[cfg(not(feature = "accessibility"))]
        let node_changed = false;
        if self.hit_test.keyboard_focus == focus
            && self.hit_test.keyboard_focus_visible == visible
            && !node_changed
        {
            return false;
        }
        let leaving = self.focused_candidate_order();
        let previous_focus = self.hit_test.keyboard_focus.clone();
        if self.hit_test.keyboard_focus != focus || node_changed {
            // A `.focused` lens on the field still holding the caret is owned
            // by the text machinery: semantic focus moving to a non-text node
            // leaves UI focus — and the binding — on the field. Only a
            // transition that actually moves the caret (a new text target) or
            // ends text focus lets this write stand.
            let caret_keeps_binding = self.hit_test.keyboard_focus.is_some()
                && self.hit_test.keyboard_focus == self.text_editing.focused_key()
                && !self
                    .text_editing
                    .text_input_targets
                    .iter()
                    .any(|target| Some(&target.interaction_key) == focus.as_ref());
            if let Some(binding) = self.hit_test.keyboard_focus_binding.take()
                && !caret_keeps_binding
            {
                binding.set(false);
            }
            self.hit_test.keyboard_focus = focus;
            self.hit_test.keyboard_focus_binding = self
                .hit_test
                .pointer_targets
                .iter()
                .filter_map(|target| target.press_slot.as_ref())
                .find(|slot| {
                    self.hit_test
                        .keyboard_focus
                        .as_ref()
                        .is_some_and(|focused| &slot.key == focused)
                })
                .and_then(|slot| slot.focus_binding.clone());
            #[cfg(feature = "accessibility")]
            {
                if self.hit_test.keyboard_focus_binding.is_none() {
                    self.hit_test.keyboard_focus_binding = node.and_then(|node| {
                        self.accessibility
                            .focus_bindings
                            .get(&node)
                            .map(|binding| binding.focused().clone())
                    });
                }
                self.accessibility.focus = node.unwrap_or(ACCESSIBILITY_ROOT_NODE_ID);
            }
            if self.hit_test.keyboard_focus_binding.is_none() {
                self.hit_test.keyboard_focus_binding = self
                    .hit_test
                    .keyboard_focus
                    .as_ref()
                    .and_then(|focused| self.embedded_index_for_key(focused))
                    .and_then(|index| {
                        self.hit_test.embedded_input_targets[index]
                            .focus_binding
                            .clone()
                    });
            }
            if let Some(binding) = self.hit_test.keyboard_focus_binding.as_ref() {
                binding.set(true);
            }
        }
        // The anchor tracks whichever focusable focus rests on now, or the
        // slot it just left — the slot's order still points at the same
        // tree position once that focusable disappears.
        self.hit_test.traversal_anchor = self
            .focused_candidate_order()
            .or(leaving)
            .or(self.hit_test.traversal_anchor);
        self.hit_test.keyboard_focus_visible = visible;
        // Both ends of the move repaint: the owner focus left drops its
        // focus visuals, the one it reached takes them. The leaving owner
        // was captured when focus arrived, so a target removed since still
        // resolves (a dead owner has nothing left to wake).
        #[cfg(feature = "accessibility")]
        self.mark_focus_owners(previous_focus, visible, node);
        #[cfg(not(feature = "accessibility"))]
        self.mark_focus_owners(previous_focus, visible);
        // The transition itself is bookkeeping, not geometry: the two
        // owners carry the focus visuals (or their live chrome takes them
        // as operands), the `.focused` bindings mark their own readers, and
        // an accessibility focus move publishes as a focus-only tree update
        // — none of it is a layout input, so nothing here may mark layout
        // (water-rs/waterui#2940). When a quiet publish cannot describe the
        // move (modal scope, un-emitted node) the root takes a paint mark —
        // the a11y emit is window-level record state, still not geometry.
        #[cfg(feature = "accessibility")]
        if node_changed
            && !self.publish_accessibility_focus(node.unwrap_or(ACCESSIBILITY_ROOT_NODE_ID))
        {
            self.context_mark_paint();
        }
        // The frame this transition needs is armed by the caller's
        // `changed` result — input dispatch, the accessibility-action path
        // and the emit pass's own flush all schedule one — so a move whose
        // only visible change rides live chrome operands raises no mark
        // and still reaches the next present.
        true
    }

    /// The tree order of the candidate keyboard focus currently rests on —
    /// the focused node's slot in the emitted tree, matching the `order`
    /// accessibility candidates carry.
    #[cfg(feature = "accessibility")]
    fn focused_candidate_order(&self) -> Option<usize> {
        let node = self.keyboard_focus_node().or_else(|| {
            self.hit_test
                .keyboard_focus
                .as_ref()
                .and_then(|key| self.focus_node_for_key(key))
        });
        node.and_then(|node| {
            self.accessibility
                .nodes
                .iter()
                .position(|(id, _)| *id == node)
        })
    }

    /// The tree order of the candidate keyboard focus currently rests on —
    /// the emission order of the target behind it, matching the `order`
    /// pointer/text-input candidates carry.
    #[cfg(not(feature = "accessibility"))]
    fn focused_candidate_order(&self) -> Option<usize> {
        self.hit_test.keyboard_focus.as_ref().and_then(|focused| {
            let candidate = self
                .hit_test
                .pointer_targets
                .iter()
                .find(|target| {
                    target
                        .press_slot
                        .as_ref()
                        .is_some_and(|slot| &slot.key == focused)
                })
                .map(|target| target.order);
            let candidate = candidate.or_else(|| {
                self.text_editing
                    .text_input_targets
                    .iter()
                    .find(|target| &target.interaction_key == focused)
                    .map(|target| target.order)
            });
            candidate.or_else(|| {
                self.hit_test
                    .embedded_input_targets
                    .iter()
                    .find(|target| &target.interaction_key == focused)
                    .map(|target| target.order)
            })
        })
    }

    /// The traversal order is the semantic order of the emitted tree: the
    /// nodes that advertise `Focus`, in emission order. The rendered runtime
    /// emits the same tree, so both runtimes share this single source — the
    /// pointer-target list plays no part in it.
    #[cfg(feature = "accessibility")]
    fn keyboard_focus_candidates(&self) -> Vec<KeyboardFocusCandidate> {
        let modal_active = self.modal_shield_active();
        self.accessibility
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, (_, node))| {
                node.supports_action(AccessibilityAction::Focus) && !node.is_hidden()
            })
            .filter_map(|(order, (node_id, _))| {
                let node_id = *node_id;
                let text_input = self
                    .text_editing
                    .text_input_targets
                    .iter()
                    .position(|target| target.accessibility_node_id == Some(node_id));
                let key = self.focus_key_for_node(node_id);
                // A widget may bind its interaction identity out of keyboard
                // focus while still advertising `Focus` to assistive clients —
                // the pointer opt-out wins for keyboard traversal.
                if key.as_ref().is_some_and(|key| {
                    self.hit_test.pointer_targets.iter().any(|target| {
                        !target.keyboard_focusable
                            && target
                                .press_slot
                                .as_ref()
                                .is_some_and(|slot| &slot.key == key)
                    })
                }) {
                    return None;
                }
                let embedded = self.embedded_index_for_node(node_id);
                if modal_active && !self.semantic_walk {
                    let modal = key.as_ref().is_some_and(|key| {
                        self.hit_test.pointer_targets.iter().any(|target| {
                            target.modal
                                && target
                                    .press_slot
                                    .as_ref()
                                    .is_some_and(|slot| &slot.key == key)
                        })
                    });
                    let modal = modal
                        || text_input
                            .is_some_and(|index| self.text_editing.text_input_targets[index].modal)
                        || embedded.is_some_and(|index| {
                            self.embedded_target_is_modal_live(
                                &self.hit_test.embedded_input_targets[index],
                            )
                        });
                    if !modal {
                        return None;
                    }
                }
                Some(KeyboardFocusCandidate {
                    key,
                    node: node_id,
                    text_input,
                    embedded,
                    order,
                })
            })
            .collect()
    }

    #[cfg(not(feature = "accessibility"))]
    fn keyboard_focus_candidates(&self) -> Vec<KeyboardFocusCandidate> {
        let modal_active = self.modal_shield_active();
        let mut candidates = Vec::<KeyboardFocusCandidate>::new();
        for target in &self.hit_test.pointer_targets {
            let Some(slot) = target.press_slot.as_ref() else {
                continue;
            };
            if (modal_active && !target.modal)
                || !target.keyboard_focusable
                || candidates
                    .iter()
                    .any(|candidate| candidate.key.as_ref() == Some(&slot.key))
            {
                continue;
            }
            candidates.push(KeyboardFocusCandidate {
                key: Some(slot.key.clone()),
                text_input: None,
                embedded: None,
                order: target.order,
            });
        }
        for (index, target) in self.text_editing.text_input_targets.iter().enumerate() {
            if (modal_active && !target.modal)
                || candidates
                    .iter()
                    .any(|candidate| candidate.key.as_ref() == Some(&target.interaction_key))
            {
                continue;
            }
            candidates.push(KeyboardFocusCandidate {
                key: Some(target.interaction_key.clone()),
                text_input: Some(index),
                embedded: None,
                order: target.order,
            });
        }
        for (index, target) in self.hit_test.embedded_input_targets.iter().enumerate() {
            if !self.embedded_target_is_modal_live(target)
                || candidates
                    .iter()
                    .any(|candidate| candidate.key.as_ref() == Some(&target.interaction_key))
            {
                continue;
            }
            candidates.push(KeyboardFocusCandidate {
                key: Some(target.interaction_key.clone()),
                text_input: None,
                embedded: Some(index),
                order: target.order,
            });
        }
        candidates.sort_unstable_by_key(|candidate| candidate.order);
        candidates
    }

    pub(crate) fn move_keyboard_focus(&mut self, reverse: bool) -> bool {
        let candidates = self.keyboard_focus_candidates();
        if candidates.is_empty() {
            #[cfg(feature = "accessibility")]
            {
                return self.set_keyboard_focus_node(None, false);
            }
            #[cfg(not(feature = "accessibility"))]
            {
                return self.set_keyboard_focus(None, false);
            }
        }
        #[cfg(feature = "accessibility")]
        let current = candidates
            .iter()
            .position(|candidate| Some(candidate.node) == self.keyboard_focus_node());
        #[cfg(not(feature = "accessibility"))]
        let current = self.hit_test.keyboard_focus.as_ref().and_then(|focused| {
            candidates
                .iter()
                .position(|candidate| candidate.key.as_ref() == Some(focused))
        });
        // With no live focus to start from, resume at the slot focus last
        // held — `traversal_anchor` survives the focusable that held it
        // going hidden or unmounted, so the next Tab lands on the nearest
        // still-visible candidate in tree order rather than restarting.
        let anchor = self.hit_test.traversal_anchor;
        let next = if reverse {
            current.map_or_else(
                || {
                    anchor.map_or(candidates.len() - 1, |anchor| {
                        candidates
                            .iter()
                            .rposition(|candidate| candidate.order < anchor)
                            .unwrap_or(candidates.len() - 1)
                    })
                },
                |index| index.checked_sub(1).unwrap_or(candidates.len() - 1),
            )
        } else {
            current.map_or_else(
                || {
                    anchor.map_or(0, |anchor| {
                        candidates
                            .iter()
                            .position(|candidate| candidate.order > anchor)
                            .unwrap_or(0)
                    })
                },
                |index| (index + 1) % candidates.len(),
            )
        };
        let candidate = &candidates[next];
        let text_input = candidate.text_input;
        let embedded = candidate.embedded;
        #[cfg(feature = "accessibility")]
        let changed =
            self.set_keyboard_focus_impl(candidate.key.clone(), Some(candidate.node), true);
        #[cfg(not(feature = "accessibility"))]
        let changed = self.set_keyboard_focus(candidate.key.clone(), true);
        let mut changed = changed;
        changed |= self.hit_test.set_embedded_focus_index(embedded);
        // The caret follows keyboard focus: traversal onto a field focuses
        // it for editing, and a non-text candidate ends editing exactly as
        // a pointer press on one does.
        changed |= self.set_focused_text_input(text_input);
        changed
    }

    /// The row-navigation context of a focused `List` row: the row siblings
    /// under its `List` parent in emission order, the focused row's index
    /// among them, and the list's scroll axis — so arrows know which pair of
    /// keys steps and `Home`/`End` know the edges. `None` when the focused
    /// node is not a `List` row: a node is a row when it carries the
    /// `ListRow` action target, which section chrome never has, so role
    /// hoisting and chrome nodes can neither fake nor lose row membership
    /// (water-rs/waterui#1223).
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "list")]
    fn list_row_context(
        &self,
        node: AccessibilityNodeId,
    ) -> Option<(Vec<AccessibilityNodeId>, usize, ScrollAxis)> {
        if !matches!(
            self.accessibility.actions.get(&node),
            Some(AccessibilityActionTarget::ListRow { .. })
        ) {
            return None;
        }
        let (parent_id, parent) = self.accessibility.nodes.iter().find(|(_, emitted)| {
            emitted.role() == AccessibilityNodeRole::List && emitted.children().contains(&node)
        })?;
        let axis = match self.accessibility.actions.get(parent_id) {
            Some(AccessibilityActionTarget::Scroll { axis, .. }) => *axis,
            _ => ScrollAxis::Vertical,
        };
        let siblings: Vec<AccessibilityNodeId> = parent
            .children()
            .iter()
            .filter(|child| {
                matches!(
                    self.accessibility.actions.get(*child),
                    Some(AccessibilityActionTarget::ListRow { .. })
                )
            })
            .copied()
            .collect();
        let index = siblings.iter().position(|sibling| *sibling == node)?;
        Some((siblings, index, axis))
    }

    /// Land keyboard focus on `dest` row: reveal it through the accessibility
    /// tree first, then move the visible focus. Rows activate only through
    /// Enter/Space, resolved the same way a pointer click on the row's centre
    /// would be (water-rs/waterui#1223). A row belonging to a selectable list
    /// also writes the selection on the way: plain arrows move it to the
    /// destination row and Shift extends the anchored range
    /// (water-rs/waterui#1226).
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "list")]
    fn navigate_list_row(
        &mut self,
        dest: AccessibilityNodeId,
        env: &Environment,
        modifiers: Modifiers,
    ) -> bool {
        let _ = self.handle_accessibility_action(
            AccessibilityActionRequest {
                action: AccessibilityAction::ScrollIntoView,
                target_node: dest,
                target_tree: AccessibilityTreeId::ROOT,
                data: None,
            },
            env,
        );
        if let Some(AccessibilityActionTarget::ListRow {
            index,
            id,
            selection: Some(selection),
            ..
        }) = self.accessibility.actions.get(&dest)
        {
            selection.write(*index, *id, modifiers);
        }
        self.set_keyboard_focus_node(Some(dest), true)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    pub(crate) fn handle_keyboard_key_down(
        &mut self,
        key: &KeyCode,
        logical_key: &keyboard_types::Key,
        modifiers: Modifiers,
        env: &Environment,
    ) -> bool {
        self.registries();
        // A declared menu or button chord claims its key before any built-in key
        // handling — Escape, Tab traversal, arrow stepping, activation and
        // focused text input — as AppKit offers key equivalents before
        // `keyDown` (water-rs/hydrolysis#247). The runner seeds the registry
        // into every window's environment — a missing one is a bug in the
        // runner, not an absent table. Chords match the press's W3C
        // `logical_key`. Without Control, Alt or Super a press is typing
        // only while a text editor holds focus: J into a focused field
        // types J, while J with nothing editable focused fires its chord —
        // the space bar included — and a bare `Delete` chord does not
        // steal the field's own delete either (water-rs/waterui#2118).
        {
            let registry =
                menu_shortcut_registry::<E>(env, "menu chords are not dispatched for this key");
            let typing = !(modifiers.control || modifiers.alt || modifiers.super_key)
                && self
                    .text_editing
                    .focused_target()
                    .is_some_and(|target| target.model.is_editable());
            if !typing
                && let Some(registry) = registry
                && registry.dispatch(
                    self.window_id,
                    logical_key,
                    modifiers,
                    self.modal_shield_active(),
                    env,
                )
            {
                return true;
            }
        }
        if matches!(key, KeyCode::Named(value) if value == "Escape")
            && let Some(modal) = self.hit_test.modal_interaction.clone()
            && modal.close_on_escape()
        {
            modal.handle_escape(env);
            return true;
        }
        // Return answers the dialog on screen with its primary action
        // whatever control holds focus — Space still activates the focused
        // one — as an alert's default button does. A dialog without a
        // primary action leaves Return to the focused control.
        #[cfg(waterui_feature = "dialog")]
        if matches!(key, KeyCode::Named(value) if value == "Enter")
            && let Some(dialog) = self.popup_menu.dialog_stack.front().cloned()
            && let Some(primary) = dialog.primary_action().cloned()
        {
            dialog.run_action(&primary, env);
            return true;
        }
        if matches!(key, KeyCode::Named(value) if value == "Escape") {
            #[cfg(feature = "accessibility")]
            if let Some(action) = self
                .keyboard_focus_node()
                .and_then(|node| self.accessibility.focus_bindings.get(&node))
                .and_then(|binding| binding.escape_action_handle().cloned())
            {
                action.run(env);
                return true;
            }
            if let Some(focused) = self.hit_test.keyboard_focus.as_ref()
                && let Some(action) = self
                    .hit_test
                    .pointer_targets
                    .iter()
                    .rev()
                    .filter_map(|target| target.press_slot.as_ref())
                    .find(|slot| &slot.key == focused)
                    .and_then(|slot| slot.escape_action.clone())
            {
                action.run(env);
                return true;
            }
        }
        // Tab traversal, including the Ctrl-modified chord: Ctrl+Tab is
        // the way keyboard focus leaves an input surface that consumes
        // plain Tab as input (GTK's text-view convention), so it traverses
        // everywhere. Alt and Super stay reserved for the window system.
        if matches!(key, KeyCode::Named(value) if value == "Tab")
            && !(modifiers.alt || modifiers.super_key)
        {
            return self.move_keyboard_focus(modifiers.shift);
        }
        let activates = matches!(key, KeyCode::Named(value) if value == "Enter" || value == "Space")
            || matches!(key, KeyCode::Character(value) if value == " ");
        let step_forward =
            matches!(key, KeyCode::Named(value) if value == "ArrowRight" || value == "ArrowUp");
        let step_backward =
            matches!(key, KeyCode::Named(value) if value == "ArrowLeft" || value == "ArrowDown");
        if step_forward || step_backward {
            #[cfg(feature = "accessibility")]
            {
                // A focused `List` row owns the arrows along the list's axis:
                // Up/Down in a vertical list, Left/Right in a horizontal one
                // step between sibling rows. The cross-axis pair keeps its
                // other meanings and falls through to the stepper handling
                // below.
                #[cfg(feature = "list")]
                if let Some(node) = self.keyboard_focus_node()
                    && let Some((siblings, index, axis)) = self.list_row_context(node)
                {
                    let delta: isize = match (axis, key) {
                        (ScrollAxis::Vertical, KeyCode::Named(name)) if name == "ArrowUp" => -1,
                        (ScrollAxis::Vertical, KeyCode::Named(name)) if name == "ArrowDown" => 1,
                        (ScrollAxis::Horizontal, KeyCode::Named(name)) if name == "ArrowLeft" => -1,
                        (ScrollAxis::Horizontal, KeyCode::Named(name)) if name == "ArrowRight" => 1,
                        _ => 0,
                    };
                    if delta != 0 {
                        let Some(dest) = index
                            .checked_add_signed(delta)
                            .filter(|next| *next < siblings.len())
                            .map(|next| siblings[next])
                        else {
                            // First row Up / last row Down: the list consumes
                            // the key rather than dropping it or leaving the
                            // list.
                            return true;
                        };
                        return self.navigate_list_row(dest, env, modifiers);
                    }
                }
                if let Some(node) = self.keyboard_focus_node() {
                    #[cfg(feature = "picker")]
                    let wheel_node = matches!(
                        self.accessibility.actions.get(&node),
                        Some(AccessibilityActionTarget::PickerWheel { .. })
                    );
                    #[cfg(not(feature = "picker"))]
                    let wheel_node = false;
                    let step_action = if wheel_node {
                        // On a vertical wheel drum, ArrowDown steps to the next
                        // item (below) and ArrowUp steps to the previous item (above).
                        if matches!(
                            key,
                            KeyCode::Named(value) if value == "ArrowDown" || value == "ArrowRight"
                        ) {
                            AccessibilityAction::Increment
                        } else {
                            AccessibilityAction::Decrement
                        }
                    } else if step_forward {
                        AccessibilityAction::Increment
                    } else {
                        AccessibilityAction::Decrement
                    };
                    if self
                        .accessibility
                        .nodes
                        .iter()
                        .any(|(id, emitted)| *id == node && emitted.supports_action(step_action))
                    {
                        return self.handle_accessibility_action(
                            AccessibilityActionRequest {
                                action: step_action,
                                target_node: node,
                                target_tree: AccessibilityTreeId::ROOT,
                                data: None,
                            },
                            env,
                        );
                    }
                }
            }
            // A widget may bind a keyboard-step affordance without advertising
            // the matching semantic actions — the pointer-bound fallback
            // covers it.
            let modal_active = self.modal_shield_active();
            let Some(focused) = self.hit_test.keyboard_focus.as_ref() else {
                return false;
            };
            let Some(action) = self
                .hit_test
                .pointer_targets
                .iter()
                .rev()
                .find(|target| {
                    (!modal_active || target.modal)
                        && target
                            .press_slot
                            .as_ref()
                            .is_some_and(|slot| &slot.key == focused)
                })
                .and_then(|target| target.keyboard_step.clone())
            else {
                return false;
            };
            let changed = (action.borrow_mut())(step_forward);
            if changed {
                self.mark_key_owner(focused, Dirty::LAYOUT);
            }
            return true;
        }
        #[cfg(feature = "accessibility")]
        // `Home`/`End` jump the focused `List` row to the first and last row
        // — consumed, so the keys do not fall through to whoever else would
        // claim them.
        #[cfg(feature = "list")]
        if let KeyCode::Named(name) = key
            && (name == "Home" || name == "End")
            && let Some(node) = self.keyboard_focus_node()
            && let Some((siblings, _, _)) = self.list_row_context(node)
        {
            if let Some(dest) = if name == "Home" {
                siblings.first()
            } else {
                siblings.last()
            } {
                return self.navigate_list_row(*dest, env, modifiers);
            }
            return true;
        }
        if !activates || modifiers.control || modifiers.alt || modifiers.super_key {
            return false;
        }
        #[cfg(feature = "accessibility")]
        if self.hit_test.keyboard_activation == KeyboardActivation::Semantic {
            let Some(node) = self.keyboard_focus_node() else {
                return false;
            };
            let editing = self.focused_text_input_accessibility_node() == Some(node);
            if !editing
                && self.accessibility.nodes.iter().any(|(id, emitted)| {
                    *id == node && emitted.supports_action(AccessibilityAction::Click)
                })
            {
                return self.handle_accessibility_action(
                    AccessibilityActionRequest {
                        action: AccessibilityAction::Click,
                        target_node: node,
                        target_tree: AccessibilityTreeId::ROOT,
                        data: None,
                    },
                    env,
                );
            }
            // A focused node that does not advertise `Click` is not
            // activatable — the pointer-press fallback would fire an action
            // the semantics say does not exist.
            return false;
        }
        let Some(focused) = self.hit_test.keyboard_focus.as_ref() else {
            return false;
        };
        let modal_active = self.modal_shield_active();
        let Some(target) = self
            .hit_test
            .pointer_targets
            .iter()
            .rev()
            .find(|target| {
                (!modal_active || target.modal)
                    && target
                        .press_slot
                        .as_ref()
                        .is_some_and(|slot| &slot.key == focused)
            })
            .cloned()
        else {
            return false;
        };
        if target.captures_drag {
            return false;
        }
        if self.hit_test.active_keyboard_target.is_some() {
            return true;
        }
        let origin = target.bounds.center();
        if let Some(slot) = target.press_slot.as_ref() {
            self.hit_test
                .interaction
                .begin_press(slot, origin, None, self.frame_instant());
        }
        if let Some(bits) = target
            .interaction
            .as_ref()
            .map_or(Some(Dirty::PAINT), |handles| handles.repaint())
        {
            Self::mark_owner(&target.owner, bits);
        }
        self.hit_test.active_keyboard_target = Some(target);
        true
    }

    pub(crate) fn handle_keyboard_key_up(&mut self, key: &KeyCode, env: &Environment) -> bool {
        self.registries();
        let activates = matches!(key, KeyCode::Named(value) if value == "Enter" || value == "Space")
            || matches!(key, KeyCode::Character(value) if value == " ");
        if !activates {
            return false;
        }
        let Some(target) = self.hit_test.active_keyboard_target.take() else {
            return false;
        };
        let point = target.bounds.center();
        // The action's verdict is "the activation landed", not a layout
        // input — the same verdict the pointer release path gives the
        // tap's action: whatever it writes marks its own readers through
        // the signal guards, so an ordinary activation changes nothing and
        // counts nothing toward this release's `changed`
        // (water-rs/waterui#2941).
        let _ = (target.action.borrow_mut())(self, point, env);
        let clear = self
            .hit_test
            .interaction
            .clear_all_presses(self.frame_instant());
        self.hit_test.interaction.mark_press_clear(&clear);
        clear.visual_changed || clear.chrome_changed
    }

    /// A synthetic focus-out release — winit resends every held key as
    /// released when the window loses focus — aborts the press it belonged
    /// to rather than completing it: the armed activation target drops
    /// without firing and the pressed affordance comes down, so a real
    /// release arriving later has nothing stale left to activate.
    pub(crate) fn cancel_keyboard_press(&mut self) -> bool {
        let cancelled = !self.hit_test.bubbled_key_sinks.is_empty();
        for entry in self.hit_test.bubbled_key_sinks.drain(..) {
            entry.sink.key(&KeyDelivery {
                pressed: false,
                logical: &entry.logical,
                code: entry.code,
                repeat: false,
                modifiers: entry.modifiers,
            });
        }
        if self.hit_test.active_keyboard_target.take().is_none() {
            return cancelled;
        }
        let clear = self
            .hit_test
            .interaction
            .clear_all_presses(self.frame_instant());
        self.hit_test.interaction.mark_press_clear(&clear);
        true
    }
}

impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    /// The rendered-runtime gesture tick: advances the engine's recognizers,
    /// then fires an armed context-menu hold whose deadline elapsed. The
    /// deadline rides `SemanticCore::next_gesture_deadline`, so the runner
    /// wakes for it — never a timer of its own. A hold that survives to the
    /// threshold opens the press point's menu through the same mount a
    /// secondary press takes, and consumes the press: pending recognizers
    /// fail as on a cancel, the captured pointer target drops, and a tap no
    /// longer fires on release.
    ///
    /// Returns whether the window must refresh: a recognizer's action that
    /// fired on its deadline marks what it changed itself, so only an opened
    /// hold menu counts.
    pub fn handle_gesture_tick(&mut self, at: Instant, env: &Environment) -> bool {
        self.registries();
        let _fired = self.core.handle_gesture_tick(at, env);
        #[cfg(not(feature = "menu"))]
        {
            false
        }
        #[cfg(feature = "menu")]
        {
            let Some(hold) = self.hit_test.pending_context_menu_hold else {
                return false;
            };
            if at.duration_since(hold.started_at) < CONTEXT_MENU_HOLD_DURATION {
                return false;
            }
            #[cfg(feature = "menu")]
            {
                self.hit_test.pending_context_menu_hold = None;
            }
            if !self.open_context_menu_at(hold.point, env) {
                return false;
            }
            self.consume_active_press(at, env);
            true
        }
    }

    /// Consumes the press the active pointer sequence carries: the
    /// content's press is cancelled — never completed — pending recognizers
    /// are failed, and the press's visual state releases. The shared
    /// teardown a context-menu hold commits with and a touch-scroll claim
    /// steals the sequence through.
    fn consume_active_press(&mut self, at: Instant, env: &Environment) {
        self.hit_test.pending_pointer_press = None;
        self.cancel_tracked_press();
        self.hit_test.active_pointer_target = None;
        let ended_drag = self.take_active_pointer_drag();
        let _ = self.clear_scrollbar_drag();
        self.text_editing.active_text_selection_drag = None;
        self.hit_test.active_press_bounds = None;
        self.hit_test.active_press_origin = None;
        let press_clear = self.hit_test.interaction.clear_all_presses(at);
        self.clear_drag_flag_for_key(ended_drag.as_ref());
        self.hit_test.interaction.mark_press_clear(&press_clear);
        let _ = self.gesture_engine.handle_pointer_cancel(at, env);
    }

    /// What a secondary press at `point` mounts: the menu of the
    /// `.context_menu` region claiming the spot — for an embedded surface,
    /// the topmost region enclosing its window rect; for anything else, the
    /// topmost region containing the point — shown through
    /// [`HydrolysisRenderer::show_context_menu`]. A touch or pen
    /// press-and-hold resolves here once it earns the gesture, so it takes
    /// the drawn presentation: the source lifts and the menu sits beside it.
    /// Returns whether a menu opened.
    #[cfg(feature = "menu")]
    fn open_context_menu_at(&mut self, point: kurbo::Point, env: &Environment) -> bool {
        let pointer_priority = self
            .hit_test
            .pointer_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.bounds.contains(point))
            .map(|(index, target)| {
                SemanticCore::<E>::target_hit_priority(target.depth, target.order, index)
            })
            .max();
        let text_priority = self.topmost_text_input_index_at_point(point).map(|index| {
            let target = &self.text_editing.text_input_targets[index];
            SemanticCore::<E>::target_hit_priority(target.depth, target.order, index)
        });
        let menu_target = if let Some((_, surface, _)) =
            self.embedded_target_wins_at(point, pointer_priority, text_priority)
        {
            let surface_bounds = surface.to_window_rect(kurbo::Rect::from_origin_size(
                kurbo::Point::ORIGIN,
                surface.local_bounds.size(),
            ));
            self.topmost_context_menu_target_enclosing(point, surface_bounds)
        } else {
            self.topmost_context_menu_target_at_point(point)
        };
        let Some(menu_target) = menu_target else {
            #[cfg(debug_assertions)]
            {
                let mut items = Vec::new();
                self.append_inspect_element_item(&mut items, point);
                if items.is_empty() {
                    return false;
                }
                return self.show_context_menu(
                    items,
                    None,
                    LayoutPoint::new(
                        crate::num_cast::f64_as_f32(point.x),
                        crate::num_cast::f64_as_f32(point.y),
                    ),
                    env,
                    true,
                );
            }
            #[cfg(not(debug_assertions))]
            {
                return false;
            }
        };
        let mut items = popup_menu_nodes(
            &menu_target.items.snapshot(),
            &menu_target.env,
            self.window_closable,
        );
        self.append_inspect_element_item(&mut items, point);
        if items.is_empty() {
            return false;
        }
        // Same inheritance the secondary-press arms apply: the declaring
        // view's environment layers over this dispatch's.
        let menu_env = menu_target.env.layered_on(env);
        (menu_target.present)(
            self,
            items,
            Some(&menu_target),
            LayoutPoint::new(
                crate::num_cast::f64_as_f32(point.x),
                crate::num_cast::f64_as_f32(point.y),
            ),
            &menu_env,
            true,
        )
    }

    /// Handles a cancelled pointer stream; returns whether anything consumed it.
    pub fn handle_pointer_cancel(&mut self, env: &Environment) -> bool {
        self.registries();
        let Some((pointer_id, pointer_kind)) = self.hit_test.active_pointer else {
            return false;
        };
        self.handle_pointer_cancel_with_source(pointer_id, pointer_kind, env)
    }

    /// Handles a cancelled pointer stream with the pointer's id and kind.
    pub fn handle_pointer_cancel_with_source(
        &mut self,
        pointer_id: u64,
        pointer_kind: PointerKind,
        env: &Environment,
    ) -> bool {
        self.registries();
        if self.hit_test.active_pointer != Some((pointer_id, pointer_kind)) {
            // A hovering mouse leaving the window holds no press, but its
            // hover still ends.
            return pointer_kind == PointerKind::Mouse && self.end_hover(env);
        }
        let at = self.frame_instant();
        #[cfg(feature = "navigation")]
        let mut refresh_requested =
            self.finish_interactive_navigation_pop(NavigationInteractivePopOutcome::Cancel);
        #[cfg(not(feature = "navigation"))]
        let mut refresh_requested = false;
        self.text_editing.active_text_selection_drag = None;
        let ended_drag = self.take_active_pointer_drag();
        refresh_requested |= self.clear_scrollbar_drag();
        self.cancel_tracked_press();
        self.hit_test.active_pointer_target = None;
        self.hit_test.active_embedded_target = None;
        self.hit_test.active_pointer = None;
        self.hit_test.active_pointer_button = None;
        self.hit_test.pending_pointer_press = None;
        #[cfg(feature = "menu")]
        {
            self.hit_test.pending_context_menu_hold = None;
        }
        self.hit_test.active_press_bounds = None;
        self.hit_test.active_press_origin = None;
        self.hit_test.pointer_press_origin = None;
        refresh_requested |= self.abandon_touch_scroll(at);
        refresh_requested |= self.cancel_active_drag(env);
        let press_clear = self.hit_test.interaction.clear_all_presses(at);
        self.clear_drag_flag_for_key(ended_drag.as_ref());
        self.hit_test.interaction.mark_press_clear(&press_clear);
        refresh_requested |= press_clear.chrome_changed;
        let frame_instant = self.core.frame_instant;
        // A cancelled drag's action marks what it changed itself.
        let _fired = self
            .core
            .gesture_engine
            .handle_pointer_cancel(frame_instant, env);
        refresh_requested |= self.end_hover(env);
        refresh_requested
    }

    /// Ends every active hover — the pointer left the window — running exit
    /// handlers and clearing hover state; returns whether anything changed.
    fn end_hover(&mut self, env: &Environment) -> bool {
        let at = self.frame_instant();
        let hover = self.hit_test.sync_hover_targets(None, env, false, at);
        self.hit_test.interaction.mark_hover_sync(&hover);
        hover.handler_changed || hover.visual_changed
    }

    /// Handles a scroll event at `(x, y)` with deltas `(dx, dy)`; `is_line_delta` selects line vs pixel units.
    ///
    /// The delta is complete on its own — a wheel notch, or a pixel delta from
    /// a platform that reports no gesture around it — so an embedded surface
    /// receives it as [`ScrollPhase::Discrete`].
    pub fn handle_scroll(&mut self, x: f32, y: f32, dx: f32, dy: f32, is_line_delta: bool) -> bool {
        self.scroll_with_phase(x, y, dx, dy, is_line_delta, ScrollPhase::Discrete)
    }

    /// The phase an embedded surface hears for a trackpad pan step whose
    /// platform phase is `phase`.
    ///
    /// winit reports one `TouchPhase` for both the fingers' phase and the
    /// platform's momentum phase, and `Moved` for a scroll that has no phase
    /// at all — a precise-delta wheel. A `Moved` or `Ended` with no gesture
    /// begun is therefore no part of a contact: it is delivered as a delta
    /// complete on its own.
    fn trackpad_scroll_phase(&mut self, phase: TouchPhase) -> ScrollPhase {
        let contact = &mut self.hit_test.trackpad_scroll_contact;
        match phase {
            TouchPhase::Started => {
                *contact = true;
                ScrollPhase::Contact(GesturePhase::Started)
            }
            TouchPhase::Moved if *contact => ScrollPhase::Contact(GesturePhase::Moved),
            TouchPhase::Ended if *contact => {
                *contact = false;
                ScrollPhase::Contact(GesturePhase::Ended)
            }
            TouchPhase::Cancelled if *contact => {
                *contact = false;
                ScrollPhase::Contact(GesturePhase::Cancelled)
            }
            TouchPhase::Moved | TouchPhase::Ended | TouchPhase::Cancelled => ScrollPhase::Discrete,
        }
    }

    /// Delivers a scroll delta to whatever consumes it at `(x, y)`: an
    /// embedded surface, with `phase`, or the scroll view under the point.
    fn scroll_with_phase(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        is_line_delta: bool,
        phase: ScrollPhase,
    ) -> bool {
        self.registries();
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        let unit = if is_line_delta {
            ScrollUnit::Line
        } else {
            ScrollUnit::Pixel
        };
        let scroll_priority = self
            .hit_test
            .scroll_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.bounds.contains(point))
            .map(|(index, target)| {
                SemanticCore::<E>::target_hit_priority(target.depth, target.order, index)
            })
            .max();
        if let Some((_, target, position)) =
            self.embedded_target_wins_at(point, scroll_priority, None)
        {
            target.sink.scroll(position, dx, dy, unit, phase);
            return true;
        }
        // Newest-registered first: every scroll container registers its target
        // before flushing its children, so a nested scroll region hit-tests
        // ahead of the one enclosing it. A region that cannot move — at its
        // edge, or on the delta's dead axis — does not consume; the delta
        // falls through to the next enclosing region.
        for target in self.hit_test.scroll_targets.iter_mut().rev() {
            if !target.bounds.contains(point) {
                continue;
            }
            let changed = (target.action.borrow_mut())(dx, dy, is_line_delta);
            if !changed {
                continue;
            }
            // A scroll offset is transform-level state outside the
            // reactive graph: the retained tree must re-encode at the
            // new offset (scene, hit-test geometry, accessibility),
            // but its placements are unchanged — no layout. The mark
            // lands on the target's owner; a dead owner retired with
            // its record, so there is nothing left to wake.
            if let Some(cell) = target.owner.upgrade() {
                cell.mark(Dirty::PAINT);
            }
            #[cfg(feature = "menu")]
            self.dismiss_active_text_context_menu();
            // A scroll inside the context-menu presentation — its
            // drawn menu or its accessory — belongs to it and does
            // not close the menu.
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            {
                #[cfg(feature = "menu")]
                let in_context_menu = self.context_menu_presentation_contains(point);
                #[cfg(not(feature = "menu"))]
                let in_context_menu = false;
                if !in_context_menu {
                    self.dismiss_active_popup_menu();
                }
            }
            return true;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn scroll_metrics_at(&self, x: f32, y: f32) -> Option<crate::scroll::ScrollMetrics> {
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        self.hit_test
            .scroll_targets
            .iter()
            .rev()
            .find(|target| target.bounds.contains(point))
            .map(|target| target.handle.metrics())
    }

    /// The stretch intensities of the scroll view under `(x, y)` — `None`
    /// while no scroll target covers it.
    #[cfg(test)]
    pub(crate) fn scroll_stretch_at(&self, x: f32, y: f32) -> Option<kurbo::Vec2> {
        let point = kurbo::Point::new(f64::from(x), f64::from(y));
        self.hit_test
            .scroll_targets
            .iter()
            .rev()
            .find(|target| target.bounds.contains(point))
            .map(|target| self.touch_stretch(target.handle.cache_key()))
    }

    /// Handles a trackpad pan at `(x, y)` with deltas and a touch phase.
    pub fn handle_trackpad_pan(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        phase: TouchPhase,
    ) -> bool {
        let phase = self.trackpad_scroll_phase(phase);
        self.scroll_with_phase(x, y, dx, dy, false, phase)
    }

    /// The platform window's touch-scroll parameters, or `None` after a
    /// contract violation when it reported none: touch scrolling is then
    /// off for the touch at hand.
    fn touch_scroll_config(&self) -> Option<crate::platform::TouchScrollConfig> {
        let config = self.hit_test.touch_scroll_config;
        if config.is_none() {
            contract_violation!("{NO_TOUCH_SCROLL_CONFIG}; the touch does not scroll");
        }
        config
    }

    /// Arms the touch-scroll claim for a `PointerKind::Touch` sequence: the
    /// motion of every scroll view under the touch stops where it is —
    /// every other scroll view's keeps running — and the new press watches
    /// for a slop crossing while its press still lands on the content
    /// under it.
    ///
    /// When the platform window reported no `touch_scroll_config` the touch
    /// is a contract violation — delivering touch input without the
    /// gesture's parameters is a host bug, not a scroll-disabled platform —
    /// and it arms no scroll: the press lands as a plain press.
    fn arm_touch_scroll(&mut self, point: kurbo::Point, button: PointerButton, at: Instant) {
        if self.touch_scroll_config().is_none() {
            return;
        }
        // The touch stops the motions of the scroll views it lands in where
        // they are — their stretches held too, as each `ScrollView` under
        // an `ACTION_DOWN` aborts its scroller and holds its edges; the
        // pending press holds them until the sequence shows whether a drag
        // takes one over.
        let (mut caught, running): (Vec<_>, Vec<_>) =
            core::mem::take(&mut self.hit_test.scroll_motions)
                .into_iter()
                .partition(|motion| {
                    let key = motion.handle().cache_key();
                    self.hit_test.scroll_targets.iter().any(|target| {
                        target.handle.cache_key() == key && target.bounds.contains(point)
                    })
                });
        self.hit_test.scroll_motions = running;
        for motion in &mut caught {
            motion.catch();
        }
        if button == PointerButton::Primary {
            self.hit_test.touch_scroll = TouchScrollGesture::Pending(TouchScrollPending {
                origin: point,
                tracker: VelocityTracker::new(at, point),
                caught,
            });
        } else {
            self.hit_test.touch_scroll = TouchScrollGesture::Idle;
            self.let_go_caught_motions(caught, at);
        }
    }

    /// Lets go of the motions a touch down caught, from rest: an offset one
    /// held past an edge springs back and a held stretch relaxes;
    /// otherwise its gesture ends where it stopped. Returns whether that
    /// needs a frame.
    fn let_go_caught_motions(&mut self, caught: Vec<ScrollMotion>, at: Instant) -> bool {
        let Some(config) = self.touch_scroll_config() else {
            return false;
        };
        caught.into_iter().fold(false, |needs_frame, motion| {
            let key = motion.handle().cache_key();
            let release = motion.let_go(&config, at);
            self.apply_touch_release(key, release) || needs_frame
        })
    }

    /// Installs what a released touch claim on the scroll view `key` names
    /// turned into: its motion runs beside every other scroll view's; an
    /// end that clamped the offset marks the view's owner. Returns whether
    /// that needs a frame.
    ///
    /// # Panics
    /// Panics when the scroll view already has a running motion: a release
    /// comes only from a touch that caught or claimed the view, which took
    /// its motion first.
    fn apply_touch_release(&mut self, key: usize, release: TouchRelease) -> bool {
        let TouchRelease { motion, clamped } = release;
        if clamped && let Some(owner) = self.try_scroll_target_owner(key) {
            SemanticCore::mark_owner(&owner, Dirty::PAINT);
        }
        let Some(motion) = motion else {
            return clamped;
        };
        assert!(
            !self
                .hit_test
                .scroll_motions
                .iter()
                .any(|running| running.handle().cache_key() == key),
            "a scroll view runs one motion at a time"
        );
        self.hit_test.scroll_motions.push(motion);
        true
    }

    /// Ends the touch-scroll gesture without a fling — the sequence was
    /// cancelled, or handed to a surface that owns its input: a claimed
    /// drag is let go from rest, so an offset it pulled past an edge
    /// springs back, and caught motions are let go the same way. Returns
    /// whether that needs a frame.
    fn abandon_touch_scroll(&mut self, at: Instant) -> bool {
        let gesture = core::mem::replace(&mut self.hit_test.touch_scroll, TouchScrollGesture::Idle);
        match gesture {
            TouchScrollGesture::Dragging(drag) => {
                self.release_touch_drag(&drag, kurbo::Vec2::ZERO, at)
            }
            TouchScrollGesture::Pending(pending) => self.let_go_caught_motions(pending.caught, at),
            TouchScrollGesture::Idle => false,
        }
    }

    /// Releases a claimed drag at `finger_velocity`: the fling it earns, or
    /// the end of its gesture. Returns whether that needs a frame.
    fn release_touch_drag(
        &mut self,
        drag: &TouchScrollDrag<E>,
        finger_velocity: kurbo::Vec2,
        at: Instant,
    ) -> bool {
        let Some(config) = self.touch_scroll_config() else {
            return false;
        };
        let key = drag.handle.cache_key();
        let release = ScrollMotion::release(
            &drag.handle,
            &drag.claim,
            finger_velocity,
            &config,
            drag.stretch.clone(),
            at,
        );
        self.apply_touch_release(key, release)
    }

    /// Drives the touch-drag scroll gesture for a `PointerKind::Touch`
    /// move and reports whether the sequence is the gesture's: while a
    /// scroll view owns the drag every delta scrolls it one to one; while
    /// the sequence is still pending, the first move past the touch slop
    /// lets the innermost enclosing scroll view able to scroll along the
    /// movement's dominant axis claim it — cancelling the content's press,
    /// never completing it.
    fn handle_touch_scroll_move(
        &mut self,
        point: kurbo::Point,
        at: Instant,
        env: &Environment,
    ) -> bool {
        let gesture = core::mem::replace(&mut self.hit_test.touch_scroll, TouchScrollGesture::Idle);
        match gesture {
            TouchScrollGesture::Dragging(mut drag) => {
                drag.tracker.record(at, point);
                // The offset moves opposite the finger: a drag up pushes it
                // down into the content.
                let changed = drag.scroll_by(drag.last.x - point.x, drag.last.y - point.y, at);
                drag.last = point;
                let owner = drag.owner.clone();
                self.hit_test.touch_scroll = TouchScrollGesture::Dragging(drag);
                if changed {
                    SemanticCore::mark_owner(&owner, Dirty::PAINT);
                }
                true
            }
            TouchScrollGesture::Pending(mut pending) => {
                pending.tracker.record(at, point);
                let displacement_x = point.x - pending.origin.x;
                let displacement_y = point.y - pending.origin.y;
                let (dominant, dominant_x) = if displacement_x.abs() > displacement_y.abs() {
                    (displacement_x, true)
                } else {
                    (displacement_y, false)
                };
                // A `Pending` gesture exists only where the press armed it
                // — with a config present — so a missing one here is the
                // host retracting its parameters mid-sequence.
                let Some(config) = self.touch_scroll_config() else {
                    self.hit_test.touch_scroll = TouchScrollGesture::Pending(pending);
                    return false;
                };
                let slop = f64::from(config.touch_slop());
                if dominant.abs() <= slop {
                    self.hit_test.touch_scroll = TouchScrollGesture::Pending(pending);
                    return false;
                }
                let claimant = if self.hit_test.active_embedded_target.is_some() {
                    // The press landed on a surface that owns its input; a
                    // scroll view never steals a sequence from it.
                    None
                } else {
                    self.touch_scroll_claimant(
                        pending.origin,
                        displacement_x,
                        displacement_y,
                        config.physics().overscroll(),
                    )
                };
                // A caught motion is taken over only by a drag of its own
                // scroll view — whose claim catches the offset where it
                // stands, and which carries on the stretch it held; every
                // other caught motion is let go again from rest.
                let claimant_key = claimant.as_ref().map(|(handle, _)| handle.cache_key());
                let (mut taken_over, caught): (Vec<_>, Vec<_>) =
                    core::mem::take(&mut pending.caught)
                        .into_iter()
                        .partition(|motion| Some(motion.handle().cache_key()) == claimant_key);
                let taken_over = taken_over.pop();
                let released = self.let_go_caught_motions(caught, at);
                let Some((handle, owner)) = claimant else {
                    return released;
                };
                // The claim steals the sequence: the content's press is
                // cancelled — never completed — through the same teardown a
                // context-menu hold commits with.
                #[cfg(feature = "menu")]
                {
                    self.hit_test.pending_context_menu_hold = None;
                }
                self.consume_active_press(at, env);
                // The crossing move applies its excess over the slop at
                // once — the content slides under the finger with no jump,
                // anchored where the dominant axis left the slop.
                let anchor = if dominant_x {
                    kurbo::Point::new(pending.origin.x + slop.copysign(dominant), pending.origin.y)
                } else {
                    kurbo::Point::new(pending.origin.x, pending.origin.y + slop.copysign(dominant))
                };
                let claim = handle.begin_gesture();
                let stretch = match config.physics().overscroll() {
                    Overscroll::Stretch(stretch) => Some(
                        taken_over
                            .and_then(ScrollMotion::into_stretch)
                            .unwrap_or_else(|| ScrollStretch::new(stretch)),
                    ),
                    Overscroll::Clamped | Overscroll::RubberBand(_) => None,
                };
                let mut drag = Box::new(TouchScrollDrag {
                    handle,
                    claim,
                    owner: owner.clone(),
                    last: point,
                    tracker: pending.tracker,
                    overscroll: config.physics().overscroll(),
                    stretch,
                });
                let changed = drag.scroll_by(anchor.x - point.x, anchor.y - point.y, at);
                self.hit_test.touch_scroll = TouchScrollGesture::Dragging(drag);
                if changed {
                    SemanticCore::mark_owner(&owner, Dirty::PAINT);
                }
                true
            }
            TouchScrollGesture::Idle => false,
        }
    }

    /// The innermost scroll view under the touch-down point able to move
    /// along the drag's dominant axis and direction — the claimant of a
    /// past-slop touch drag. Newest-registered first, the same hit order
    /// [`Self::handle_scroll`] walks. Under rubber-band and stretch edges
    /// a view with any room along the axis claims the drag whatever its
    /// offset — a drag at an edge toward it bands past it, as
    /// `UIScrollView` with `bounces` does, or stretches it, as
    /// `ScrollView` claims any drag past the slop; under clamped edges only
    /// room left in the drag's direction claims it.
    fn touch_scroll_claimant(
        &self,
        origin: kurbo::Point,
        displacement_x: f64,
        displacement_y: f64,
        overscroll: Overscroll,
    ) -> Option<(
        crate::scroll::ScrollHandle,
        Weak<crate::renderer::NodeCell<E>>,
    )> {
        const EPSILON: f64 = 0.000_01;
        let dominant_x = displacement_x.abs() > displacement_y.abs();
        let bounces = !matches!(overscroll, Overscroll::Clamped);
        // Whether an axis at `offset` within `0..=max` can move the way the
        // finger's `displacement` pushes it. The finger's sign flips into
        // the offset's: a drag up (negative displacement) pushes the offset
        // toward its max.
        let able = |displacement: f64, offset: f64, max: f64| {
            if bounces {
                max > EPSILON
            } else if displacement > 0.0 {
                offset > EPSILON
            } else {
                offset < max - EPSILON
            }
        };
        self.hit_test
            .scroll_targets
            .iter()
            .rev()
            .find_map(|target| {
                if !target.bounds.contains(origin) {
                    return None;
                }
                let metrics = target.handle.metrics();
                let claims = match (target.handle.axis(), dominant_x) {
                    (ScrollAxis::Horizontal | ScrollAxis::All, true) => {
                        able(displacement_x, metrics.offset_x, metrics.max_x)
                    }
                    (ScrollAxis::Vertical | ScrollAxis::All, false) => {
                        able(displacement_y, metrics.offset_y, metrics.max_y)
                    }
                    (ScrollAxis::Horizontal, false) | (ScrollAxis::Vertical, true) => false,
                    (other, _) => {
                        contract_violation!(
                            "scroll axis variant {other:?} is not supported by hydrolysis; the scroll view does not claim the touch"
                        );
                        false
                    }
                };
                claims.then(|| (target.handle.clone(), target.owner.clone()))
            })
    }

    /// Releases the touch-drag scroll gesture: a claimed drag whose
    /// release velocity earns a fling starts it on the claimed handle;
    /// anything else ends the gesture plainly. Returns whether the gesture
    /// changed something the frame must show.
    fn finish_touch_scroll(&mut self, at: Instant) -> bool {
        let gesture = core::mem::replace(&mut self.hit_test.touch_scroll, TouchScrollGesture::Idle);
        match gesture {
            TouchScrollGesture::Dragging(drag) => {
                let velocity = drag.tracker.velocity(at);
                self.release_touch_drag(&drag, velocity, at)
            }
            // A tap on a moving scroll view stops it and lets it go: an
            // offset caught past an edge springs back from rest.
            TouchScrollGesture::Pending(pending) => self.let_go_caught_motions(pending.caught, at),
            TouchScrollGesture::Idle => false,
        }
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// The `OnKeyPress` chain enclosing a registration, folded into
    /// [`HitTestState::root_key_handlers`]: with nothing focused, a key
    /// bubbles only through the scopes enclosing every registration of the
    /// frame — the longest common ancestor of the snapshots.
    pub(crate) fn snapshot_key_handlers(&mut self) -> Option<Rc<KeyHandlerNode>> {
        let chain = self.key_handler_stack.clone();
        if self.hit_test.root_key_chain_seen {
            self.hit_test.root_key_handlers =
                common_key_handler_scope(self.hit_test.root_key_handlers.take(), chain.clone());
        } else {
            self.hit_test.root_key_chain_seen = true;
            self.hit_test.root_key_handlers.clone_from(&chain);
        }
        chain
    }

    #[cfg(feature = "navigation")]
    pub(crate) fn register_pointer_drag_target<F>(&mut self, bounds: kurbo::Rect, action: F)
    where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        self.register_pointer_target_action(
            bounds,
            true,
            None,
            Rc::new(RefCell::new(action)),
            self.render_depth,
        );
    }

    /// Computes a platform-view leaf's placement in window hit-test space:
    /// the leaf's rect clipped to the open hit clips (a scrolled-off child
    /// keeps only its remaining slice) plus the hit-test order claimed on its
    /// behalf — the same order every interactive target uses, which is what
    /// makes "placed later" mean "stacked above" for the host.
    ///
    /// Returns `(clipped bounds, order)`; an empty clipped rect means the leaf
    /// is fully clipped away.
    /// Pushes the leaf's retained placement record; the resolved bounds and
    /// paint rank are written into the sink table at materialization.
    pub(crate) fn register_platform_view_placement(
        &mut self,
        local: kurbo::Rect,
        table: Rc<RefCell<crate::platform_view::PlatformViewTable>>,
        placement: crate::platform_view::PlatformViewPlacement,
    ) {
        self.register_retained(
            mount::PlatformViewRegistration { table, placement },
            local,
            |regs| &mut regs.platform_view_placements,
        );
    }

    pub(crate) fn register_pointer_click_target<F>(&mut self, bounds: kurbo::Rect, action: F)
    where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        self.register_pointer_target_action(
            bounds,
            false,
            None,
            Rc::new(RefCell::new(action)),
            self.render_depth,
        );
    }

    pub(crate) fn register_pointer_target_action(
        &mut self,
        bounds: kurbo::Rect,
        captures_drag: bool,
        press_slot: Option<PressSlot>,
        action: PointerAction<E>,
        depth: usize,
    ) {
        let interaction = press_slot
            .as_ref()
            .and_then(|slot| self.hit_test.interaction.handles_for(slot));
        let modal = press_slot.as_ref().is_some_and(|slot| slot.modal);
        let key_handlers = self.snapshot_key_handlers();
        self.register_retained(
            PointerTarget {
                to_local: kurbo::Affine::IDENTITY,
                owner: Weak::new(),
                bounds,
                captures_drag,
                action_dirty: Dirty::LAYOUT,
                depth,
                order: 0,
                press_slot,
                owners: self.owner_stack.clone(),
                interaction,
                action,
                track: None,
                keyboard_step: None,
                press_filter: None,
                keyboard_focusable: false,
                modal,
                key_handlers,
            },
            bounds,
            |regs| &mut regs.pointer_targets,
        );
    }

    /// Registers an opaque occlusion for `bounds`: an overlay's painted panel
    /// must own every press inside it, whatever hit regions the content
    /// beneath carries (water-rs/hydrolysis#260).
    ///
    /// The pointer target runs first in dispatch order for its rect —
    /// `action` answers `true`, so a press inside the panel is consumed
    /// without touching content press targets underneath. The
    /// `gesture_occluders` record is the gesture side of the same contract:
    /// when the engine picks its candidates at pointer-down, targets whose
    /// order is below the covering occluder's never reach it — no recognizer
    /// under the panel is armed, of any kind, so nothing fires on release or
    /// hold.
    ///
    /// Register the occluder BEFORE the overlay's own controls flush — they
    /// take a later order and outrank it inside the panel. `bounds` is the
    /// panel's painted rect in hit space; a press outside it is the
    /// dismiss-and-pass-through the overlay already implements, which this
    /// target must not shadow.
    /// `bounds` is already in window space (overlay frames are resolved
    /// before registration). The records still anchor at the recording
    /// placement — the presentation host's own identity-chain slot — so
    /// the occluder ranks under the host's paint order (a window-anchored
    /// occluder would rank above the host's own content and swallow its
    /// clicks), while the identity transform keeps the window-space rect
    /// verbatim.
    pub(crate) fn register_hit_test_occluder(&mut self, bounds: kurbo::Rect) {
        let key_handlers = self.snapshot_key_handlers();
        let anchor = self.current_placement();
        self.register_retained_at(
            PointerTarget {
                to_local: kurbo::Affine::IDENTITY,
                owner: Weak::new(),
                bounds,
                captures_drag: false,
                action_dirty: Dirty::PAINT,
                depth: self.render_depth,
                order: 0,
                press_slot: None,
                owners: self.owner_stack.clone(),
                interaction: None,
                action: Rc::new(RefCell::new(
                    |_: &mut Self, _: kurbo::Point, _: &Environment| true,
                )),
                track: None,
                keyboard_step: None,
                press_filter: None,
                keyboard_focusable: false,
                modal: false,
                key_handlers,
            },
            bounds,
            &anchor,
            |regs| &mut regs.pointer_targets,
        );
        self.register_retained_at((), bounds, &anchor, |regs| &mut regs.gesture_occluders);
    }

    /// Runs `f` against the gesture engine with every target occluded at
    /// `point` filtered out of its candidate list, then restores the list.
    ///
    /// The engine arms every recognizer in the topmost group under the point
    /// — a choice it can only make among what it can see. Two kinds of
    /// occluder hide the targets painted underneath:
    ///
    /// - The explicit `gesture_occluders` an overlay registers for its painted
    ///   panel bounds: candidates offered for a press inside the panel are
    ///   exactly the registrations that outrank the highest covering
    ///   occluder, so the overlay's own controls stay armable and nothing
    ///   below the panel can arm (water-rs/hydrolysis#260).
    /// - Every pointer target covering the point is an occluder for the
    ///   gesture regions it outranks: a press belongs to the topmost
    ///   hittable target at the point, whichever engine carries it, so a
    ///   control painted over content — the layer a `when` mounts over a
    ///   list, a sibling in a `zstack` — stops the regions beneath it
    ///   without registering a panel occluder. Ancestry relaxes the rule:
    ///   a press target whose owner sits in the gesture's owner chain (a
    ///   container's press, or the view the gesture is attached to) never
    ///   hides that gesture, since nested targets settle the press among
    ///   themselves.
    ///
    /// [`GestureEngine::swap_targets`] splices the filtered list in for the
    /// duration of the call. The clone shares each target's recognizer, so
    /// the armed set and the restored list are the same state machines.
    /// Whether a disjoint gesture region painted above a target at `(order, owners)`
    /// covers `point` and therefore owns the press instead of the target.
    ///
    /// Regions enclosing the target (a wrapping `.on_tap`) or nested inside it
    /// (claimed via `gesture_claims_press`) are excluded so nested targets
    /// settle the press under their own rules.
    pub(crate) fn occluded_by_gesture_region(
        &self,
        point: kurbo::Point,
        order: usize,
        owners: &[RetainedIdentity],
    ) -> bool {
        self.hit_test.gesture_regions.iter().any(|region| {
            region.order > order
                && region.bounds.contains(point)
                && !region
                    .owners
                    .last()
                    .is_some_and(|owner| owners.contains(owner))
                && !owners.last().is_some_and(|owner| {
                    region.owners.last() != Some(owner) && region.owners.contains(owner)
                })
        })
    }

    pub(crate) fn with_unoccluded_gesture_targets<R>(
        &mut self,
        point: kurbo::Point,
        f: impl FnOnce(&mut crate::gesture::GestureEngine) -> R,
    ) -> R {
        let cutoff = self
            .hit_test
            .gesture_occluders
            .iter()
            .filter(|(bounds, _)| bounds.contains(point))
            .map(|(_, order)| *order)
            .max();
        let covering_targets: Vec<(usize, &[RetainedIdentity])> = self
            .hit_test
            .pointer_targets
            .iter()
            .filter(|target| target.bounds.contains(point))
            .map(|target| (target.order, target.owners.as_slice()))
            .chain(
                self.text_editing
                    .text_input_targets
                    .iter()
                    .filter(|target| target.bounds.contains(point))
                    .map(|target| (target.order, target.owners.as_slice())),
            )
            .chain(
                self.hit_test
                    .embedded_input_targets
                    .iter()
                    .filter(|target| target.local_position(point).is_some())
                    .map(|target| (target.order, target.owners.as_slice())),
            )
            .collect();
        if cutoff.is_none() && covering_targets.is_empty() {
            return f(&mut self.gesture_engine);
        }
        let occluded_by_target = |target: &crate::gesture::GestureTarget| {
            covering_targets.iter().any(|(order, owners)| {
                *order > target.order
                    && !owners.last().is_some_and(|owner| {
                        self.hit_test
                            .gesture_regions
                            .iter()
                            .find(|region| region.order == target.order)
                            .is_some_and(|region| region.owners.contains(owner))
                    })
            })
        };
        let mut all = Vec::new();
        self.gesture_engine.swap_targets(&mut all);
        let mut kept: Vec<crate::gesture::GestureTarget> = all
            .iter()
            .filter(|target| {
                cutoff.is_none_or(|cutoff| target.order >= cutoff) && !occluded_by_target(target)
            })
            .cloned()
            .collect();
        self.gesture_engine.swap_targets(&mut kept);
        let out = f(&mut self.gesture_engine);
        self.gesture_engine.swap_targets(&mut kept);
        self.gesture_engine.swap_targets(&mut all);
        out
    }

    /// Registers a scrollbar-gutter drag target: it captures the press like any
    /// drag target, but its changes are transform-level (a scroll offset), so
    /// they schedule a re-encode instead of a layout refresh.
    pub(crate) fn register_scrollbar_drag_target<F>(&mut self, bounds: kurbo::Rect, action: F)
    where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        let key_handlers = self.snapshot_key_handlers();
        self.register_retained(
            PointerTarget {
                to_local: kurbo::Affine::IDENTITY,
                owner: Weak::new(),
                bounds,
                captures_drag: true,
                action_dirty: Dirty::PAINT,
                depth: self.render_depth,
                order: 0,
                press_slot: None,
                owners: self.owner_stack.clone(),
                interaction: None,
                action: Rc::new(RefCell::new(action)),
                track: None,
                keyboard_step: None,
                press_filter: None,
                keyboard_focusable: false,
                modal: false,
                key_handlers,
            },
            bounds,
            |regs| &mut regs.pointer_targets,
        );
    }

    /// The grab offset of the in-flight scrollbar drag owned by `key`, if any.
    pub(crate) fn scrollbar_drag_grab(&self, key: usize) -> Option<f64> {
        self.hit_test
            .active_scrollbar_drag
            .as_ref()
            .filter(|drag| drag.key == key)
            .map(|drag| drag.grab)
    }

    /// Records the start of a scrollbar-thumb drag for the scroll slot `key`.
    /// The drag's owner is the `ScrollTarget` holding that handle — the
    /// dispatch runs outside any record, so it looks the owner up through
    /// the registry rather than asking the reader.
    pub(crate) fn begin_scrollbar_drag(&mut self, key: usize, grab: f64) {
        let owner = self.scroll_target_owner(key);
        Self::mark_owner(&owner, Dirty::PAINT);
        self.hit_test.active_scrollbar_drag = Some(ScrollbarDrag { key, grab, owner });
    }

    /// Whether the scroll slot `key` currently owns a scrollbar-thumb drag
    /// (drawn with a widened thumb).
    pub(crate) fn scrollbar_drag_active(&self, key: usize) -> bool {
        self.hit_test
            .active_scrollbar_drag
            .as_ref()
            .is_some_and(|drag| drag.key == key)
    }

    /// Register the drag source for `draggable`. The payload is read when
    /// the drag begins — the action snapshots the [`Draggable`]'s signal then,
    /// so a binding-backed payload carries its current value.
    pub(crate) fn register_draggable_target(
        &mut self,
        bounds: kurbo::Rect,
        draggable: Rc<Draggable>,
    ) {
        self.register_pointer_target_action(
            bounds,
            true,
            None,
            Rc::new(RefCell::new(
                move |renderer: &mut Self, point: kurbo::Point, env: &Environment| {
                    renderer.begin_or_update_drag(draggable.payload(), point, env)
                },
            )),
            self.render_depth,
        );
    }

    /// Register a drop target from pre-wrapped, shareable handler handles. A
    /// retained `Wrapper` node wraps the destination's handlers once at build and
    /// re-registers the same `Rc`s on every flush (it holds the destination by
    /// reference and cannot move the handlers out each frame).
    pub(crate) fn register_drop_destination_handles(
        &mut self,
        bounds: kurbo::Rect,
        handles: &DropDestinationHandles,
        env: &Environment,
    ) {
        self.register_retained(
            DropTarget {
                owner: Weak::new(),
                bounds,
                key: DropTargetKey {
                    depth: self.render_depth,
                    order: 0,
                },
                env: env.clone(),
                destination: Rc::clone(&handles.destination),
            },
            bounds,
            |regs| &mut regs.drop_targets,
        );
    }
}

impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    #[cfg(any(test, feature = "list", feature = "navigation"))]
    pub(crate) fn bind_interaction_target(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        self.bind_interaction_target_with_focus(key, bounds, env, None, false, None)
    }

    #[cfg(test)]
    pub(crate) fn bind_interaction_target_with_motion(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
        motion: InteractionMotion,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        self.bind_interaction_target_with_focus(key, bounds, env, None, false, Some(motion))
    }

    /// Binds an interaction target for a control that supports the disabled
    /// state: a disabled control samples an at-rest [`InteractionState`]
    /// (with its `disabled` flag set) and registers no hover target, so the
    /// pointer neither hovers nor presses it.
    #[cfg(all(hydrolysis_hosted, hydrolysis_gpu))]
    pub(crate) fn bind_control_interaction_target(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
        disabled: bool,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        self.bind_interaction_target_with_focus(key, bounds, env, None, disabled, None)
    }

    /// Binds the interaction target of a control whose chrome is
    /// engine-realized ([`LiveChrome`](crate::renderer::chrome::LiveChrome),
    /// water-rs/waterui#1433) from `chrome`, on its touch `target`. Hover,
    /// press and focus changes move the chrome's live operands — the caller
    /// attaches it to the returned handles — and mark nothing, so they
    /// neither re-render nor repaint the control. A control under an
    /// `InteractionReport` still re-renders on each change: the report's
    /// binding is written at bind time. The press slot carries the chrome's
    /// hit-region slop and cancel distance.
    pub(crate) fn bind_live_chrome_target(
        &mut self,
        key: InteractionKey,
        target: kurbo::Rect,
        env: &Environment,
        disabled: bool,
        chrome: &crate::theme::Chrome,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        let motion = crate::renderer::chrome::LiveChrome::handle_motion(chrome);
        self.bind_live_target(key, target, env, disabled, motion, chrome.get_hit(), None)
    }

    /// [`Self::bind_live_chrome_target`] for the chrome of a text input,
    /// whose focus is the text caret's: `focused` shows focus on the chrome
    /// whether or not keyboard focus is visible, as a field draws it for a
    /// click as much as for a key.
    #[cfg(any(
        feature = "text-field",
        feature = "secure-field",
        feature = "color-picker"
    ))]
    pub(crate) fn bind_live_field_target(
        &mut self,
        key: InteractionKey,
        target: kurbo::Rect,
        env: &Environment,
        disabled: bool,
        chrome: &crate::theme::Chrome,
        focused: bool,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        let motion = crate::renderer::chrome::LiveChrome::handle_motion(chrome);
        self.bind_live_target(
            key,
            target,
            env,
            disabled,
            motion,
            chrome.get_hit(),
            Some(InteractionFocus::visible(focused)),
        )
    }

    /// Binds a non-chrome tap target that reports interaction state through
    /// [`InteractionReport`](waterui_interaction::interaction::InteractionReport).
    pub(crate) fn bind_reported_tap_target(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
        disabled: bool,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        self.bind_interaction_target_with_focus(key, bounds, env, None, disabled, None)
    }

    /// Binds the interaction target of a toggle whose parts are
    /// engine-realized ([`LiveToggle`](crate::renderer::live_toggle::LiveToggle))
    /// from `control`, on its touch `target`: the same live binding
    /// [`Self::bind_live_chrome_target`] makes.
    #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
    pub(crate) fn bind_live_toggle_target(
        &mut self,
        key: InteractionKey,
        target: kurbo::Rect,
        env: &Environment,
        disabled: bool,
        control: &crate::theme::ToggleControl,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        let motion = crate::renderer::live_toggle::LiveToggle::handle_motion(control);
        self.bind_live_target(key, target, env, disabled, motion, control.get_hit(), None)
    }

    /// Binds the interaction target of one segment of a segmented picker
    /// whose parts are engine-realized
    /// ([`LiveSegmented`](crate::renderer::live_segmented::LiveSegmented))
    /// from `look`, on the segment's touch `target`, the segment wearing
    /// `chrome`: the same live binding [`Self::bind_live_chrome_target`]
    /// makes.
    #[cfg(feature = "picker")]
    pub(crate) fn bind_live_segment_target(
        &mut self,
        key: InteractionKey,
        target: kurbo::Rect,
        env: &Environment,
        disabled: bool,
        look: &crate::theme::SegmentedLook,
        chrome: Option<&crate::theme::Chrome>,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        let motion = crate::renderer::live_segmented::LiveSegmented::handle_motion(look, chrome);
        self.bind_live_target(
            key,
            target,
            env,
            disabled,
            motion,
            look.chrome().get_hit(),
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the live bindings differ only in the motion, the hit region and the focus they pass"
    )]
    fn bind_live_target(
        &mut self,
        key: InteractionKey,
        target: kurbo::Rect,
        env: &Environment,
        disabled: bool,
        motion: InteractionMotion,
        hit: &crate::theme::HitRegion,
        focus: Option<InteractionFocus>,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        let (state, mut slot, handles) = self.bind_interaction_target_with_focus(
            key,
            target,
            env,
            focus,
            disabled,
            Some(motion),
        );
        slot.slop = f64::from(hit.get_slop());
        slot.cancel_distance = f64::from(hit.get_cancel_distance());
        (state, slot, handles)
    }

    #[cfg(test)]
    pub(crate) fn bind_focused_control_interaction_target(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
        focused: bool,
        disabled: bool,
        motion: InteractionMotion,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        self.bind_interaction_target_with_focus(
            key,
            bounds,
            env,
            Some(InteractionFocus::visible(focused)),
            disabled,
            Some(motion),
        )
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
    )]
    fn bind_interaction_target_with_focus(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        env: &Environment,
        focus: Option<InteractionFocus>,
        disabled: bool,
        live_motion: Option<InteractionMotion>,
    ) -> (InteractionState, PressSlot, Rc<InteractionLayerHandles>) {
        // `WidgetInteractionInput::bounds` filters inherited press waves by
        // origin — origins are window-space points, so the check needs the
        // resolved window rect, not the node-local `bounds` the register
        // calls take.
        let window_bounds = self
            .current_placement()
            .resolve_hit(bounds)
            .map_or(kurbo::Rect::ZERO, |resolved| resolved.rect);
        let keyboard_focused = self.hit_test.keyboard_focus.as_ref() == Some(&key);
        let focus = if focus.is_some_and(|focus| focus.visible) {
            focus
        } else if keyboard_focused {
            Some(InteractionFocus::visible(
                self.hit_test.keyboard_focus_visible,
            ))
        } else {
            focus
        };
        let owner = self.registration_owner();
        let (hover_slot, hovered) = self.hit_test.interaction.bind_hover(&key, &owner);
        if disabled {
            // No hover target is registered for a disabled control, so pointer
            // moves never sync its slot; reset it so a stale hover from before
            // the control was disabled does not resurface on re-enable.
            self.hit_test.interaction.set_hovering(&hover_slot, false);
        }
        let live = live_motion.is_some();
        let motion = live_motion.unwrap_or_default();
        let now = self.frame_instant();
        let (mut flags, mut press_slot, handles) =
            self.core.hit_test.interaction.bind_widget_state(
                &key,
                WidgetInteractionInput {
                    bounds: window_bounds,
                    hovered,
                    focus,
                    disabled,
                },
                &motion,
                &mut self.core.animation_controller,
                now,
                &owner,
            );
        if env
            .get::<ModalInteraction>()
            .is_some_and(crate::theme::ModalInteraction::is_active)
        {
            press_slot.modal = true;
            self.register_modal_scope(env);
        }
        if let Some(focus_binding) = env.get::<InteractionFocusBinding>() {
            press_slot.focus_binding = Some(focus_binding.focused().clone());
            press_slot.escape_action = focus_binding.escape_action_handle().cloned();
            if keyboard_focused {
                focus_binding.focused().set(true);
                self.hit_test.keyboard_focus_binding = Some(focus_binding.focused().clone());
            }
        }
        flags = self.interaction_state_flags(env, &key, flags);
        self.hit_test.interaction.set_reported_state(&key, flags);
        self.claim_interaction_reports(env, flags);
        // A widget that draws its hover/focus/press state layers from the
        // sampled state each flush is state-dependent by construction: a press
        // or hover change must schedule a re-flush (not just a re-present of
        // the stale scene). Engine-realized chrome is not, unless a report
        // binding needs the bind-time write.
        if !live || env.get::<InteractionReport>().is_some() {
            handles.mark_chrome_state_dependent();
        }
        if !disabled {
            self.core.register_retained(
                HoverTarget {
                    owner: Weak::new(),
                    bounds,
                    to_local: kurbo::Affine::IDENTITY,
                    slot: hover_slot,
                    handles: Some(Rc::clone(&handles)),
                    on_enter: None,
                    on_move: None,
                    on_exit: None,
                },
                bounds,
                |regs| &mut regs.hover_targets,
            );
        }
        (flags, press_slot, handles)
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// The `InteractionKey` of the pointer target currently owning the active
    /// drag, resolved through the persisted drag signature or cached key so
    /// the answer survives the target list being rebuilt between frames.
    fn active_pointer_drag_key(&self) -> Option<InteractionKey> {
        if let Some(key) = &self.hit_test.active_pointer_drag_key {
            return Some(key.clone());
        }
        let (depth, order) = self.hit_test.active_pointer_drag_signature?;
        self.hit_test
            .pointer_targets
            .iter()
            .find(|target| target.captures_drag && target.depth == depth && target.order == order)
            .and_then(|target| target.press_slot.as_ref().map(|slot| slot.key.clone()))
    }

    /// The pointer kind driving the active press/drag sequence, if any.
    #[cfg(feature = "slider")]
    pub(crate) fn active_pointer_kind(&self) -> Option<PointerKind> {
        self.hit_test.active_pointer.map(|(_, kind)| kind)
    }

    /// Ends the active pointer drag capture and returns its `InteractionKey`,
    /// if any, so callers can clear any lingering `DRAGGED` flag on its chrome.
    fn take_active_pointer_drag(&mut self) -> Option<InteractionKey> {
        let key = self.active_pointer_drag_key();
        self.hit_test.active_pointer_drag_target = None;
        self.hit_test.active_pointer_drag_owner = Weak::new();
        self.hit_test.active_pointer_drag_dirty = None;
        self.hit_test.active_pointer_drag_signature = None;
        self.hit_test.active_pointer_drag_key = None;
        key
    }

    /// Tells the active press's control, when it tracks its press, that the
    /// press was taken away.
    fn cancel_tracked_press(&self) {
        if let Some(track) = self
            .hit_test
            .active_pointer_target
            .as_ref()
            .and_then(|target| target.track.clone())
        {
            (track.borrow_mut())(Track::Cancel);
        }
    }

    /// Clears a lingering `DRAGGED` flag on `key`'s live chrome when a pointer
    /// drag ends after its press wave was already cleared.
    fn clear_drag_flag_for_key(&self, key: Option<&InteractionKey>) {
        if let Some(handles) = key.and_then(|key| self.hit_test.interaction.handles_for_key(key)) {
            handles.end_drag();
        }
    }

    /// Resolves the full [`InteractionState`] `key` reports: the sampled
    /// hover/press/focus-visible/disabled flags the interaction state already
    /// carries, DRAGGED while this target owns the active pointer drag, and
    /// SELECTED when the outermost interactive control under a [`Selected`]
    /// scope reads `true`.
    fn interaction_state_flags(
        &mut self,
        env: &Environment,
        key: &InteractionKey,
        mut flags: InteractionState,
    ) -> InteractionState {
        if self
            .active_pointer_drag_key()
            .is_some_and(|drag| drag == *key)
        {
            flags |= InteractionState::DRAGGED;
        }
        if let Some(selected) = env.get::<Selected>()
            && self.hit_test.interaction.claim_selected(selected, key)
            && self.read_signal(&selected.0)
        {
            flags |= InteractionState::SELECTED;
        }
        flags
    }

    /// The [`InteractionState`] a bound control resolved to — how draw sites
    /// read back the state the reporting bookkeeping already computed.
    pub(crate) fn reported_interaction_state(&self, key: &InteractionKey) -> InteractionState {
        self.hit_test.interaction.reported_state(key)
    }

    /// Whether `key`'s owner claims the nearest [`Selected`] scope and the
    /// scope reads `true` — the accessibility announcement counterpart of the
    /// SELECTED flag the interaction flags carry.
    #[cfg(feature = "accessibility")]
    pub(crate) fn control_selected(&mut self, env: &Environment, key: &InteractionKey) -> bool {
        let Some(selected) = env.get::<Selected>() else {
            return false;
        };
        self.hit_test.interaction.claim_selected(selected, key) && self.read_signal(&selected.0)
    }

    /// Writes `state` into every [`InteractionReport`] scope this control
    /// claims — the outermost interactive control inside each reporting view
    /// owns the write — and only when the value changed, so a report never
    /// signals no-op updates.
    fn claim_interaction_reports(&mut self, env: &Environment, state: InteractionState) {
        for index in 0.. {
            let Some(report) = env.get_nth::<InteractionReport>(index) else {
                break;
            };
            if !self.hit_test.interaction.claim_report(report) {
                continue;
            }
            if report.0.snapshot() != state {
                report.0.set(state);
            }
        }
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Registers an active [`ModalInteraction`] scope an environment overlay
    /// introduces — the Escape target and keyboard-trap owner for the subtree
    /// it scopes. Called when the node carrying the metadata is emitted, on
    /// the rendered flush and the headless semantic walk alike, so the scope
    /// exists whether or not anything beneath it binds an interaction target.
    /// The modal record carries no geometry: materialization keeps the
    /// frontmost live entry on a paint-resolving chain — the same
    /// "topmost wins" the per-frame overwrite gave.
    pub(crate) fn register_modal_scope(&mut self, env: &Environment) {
        if let Some(modal) = env
            .get::<ModalInteraction>()
            .filter(|modal| modal.is_active())
        {
            self.register_retained(modal.clone(), kurbo::Rect::ZERO, |regs| {
                &mut regs.modal_scope
            });
        }
    }

    pub(crate) fn register_interactive_pointer_target<F>(
        &mut self,
        bounds: kurbo::Rect,
        press_slot: PressSlot,
        action: F,
    ) where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        self.register_interactive_pointer_target_with_keyboard(bounds, press_slot, true, action);
    }

    pub(crate) fn register_interactive_pointer_target_with_keyboard<F>(
        &mut self,
        bounds: kurbo::Rect,
        press_slot: PressSlot,
        keyboard_focusable: bool,
        action: F,
    ) where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        self.register_press_target(bounds, press_slot, keyboard_focusable, action, None);
    }

    /// Registers a keyboard-focusable press target whose control tracks its
    /// press itself ([`Track`]); `action` answers keyboard activation.
    pub(crate) fn register_tracked_pointer_target<F>(
        &mut self,
        bounds: kurbo::Rect,
        press_slot: PressSlot,
        track: TrackAction,
        action: F,
    ) where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        self.register_press_target(bounds, press_slot, true, action, Some(track));
    }

    fn register_press_target<F>(
        &mut self,
        bounds: kurbo::Rect,
        press_slot: PressSlot,
        keyboard_focusable: bool,
        action: F,
        track: Option<TrackAction>,
    ) where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
    {
        let interaction = self.hit_test.interaction.handles_for(&press_slot);
        let modal = press_slot.modal;
        let key_handlers = self.snapshot_key_handlers();
        self.register_retained(
            PointerTarget {
                to_local: kurbo::Affine::IDENTITY,
                owner: Weak::new(),
                bounds,
                captures_drag: false,
                action_dirty: Dirty::LAYOUT,
                depth: self.render_depth,
                order: 0,
                press_slot: Some(press_slot),
                owners: self.owner_stack.clone(),
                interaction,
                action: Rc::new(RefCell::new(action)),
                track,
                keyboard_step: None,
                press_filter: None,
                keyboard_focusable,
                modal,
                key_handlers,
            },
            bounds,
            |regs| &mut regs.pointer_targets,
        );
    }

    #[cfg(feature = "slider")]
    pub(crate) fn register_interactive_pointer_drag_target<F, K>(
        &mut self,
        bounds: kurbo::Rect,
        press_slot: PressSlot,
        press_filter: Option<PressFilter>,
        action: F,
        keyboard_step: K,
    ) where
        F: 'static + FnMut(&mut Self, kurbo::Point, &Environment) -> bool,
        K: 'static + FnMut(bool) -> bool,
    {
        let interaction = self.hit_test.interaction.handles_for(&press_slot);
        let modal = press_slot.modal;
        let key_handlers = self.snapshot_key_handlers();
        self.register_retained(
            PointerTarget {
                to_local: kurbo::Affine::IDENTITY,
                owner: Weak::new(),
                bounds,
                captures_drag: true,
                action_dirty: Dirty::PAINT,
                depth: self.render_depth,
                order: 0,
                press_slot: Some(press_slot),
                owners: self.owner_stack.clone(),
                interaction,
                action: Rc::new(RefCell::new(action)),
                track: None,
                keyboard_step: Some(Rc::new(RefCell::new(keyboard_step))),
                press_filter,
                keyboard_focusable: true,
                modal,
                key_handlers,
            },
            bounds,
            |regs| &mut regs.pointer_targets,
        );
    }

    pub(crate) fn ensure_active_pointer_drag_target_is_live(&mut self) {
        let Some(active) = self.hit_test.active_pointer_drag_target.as_ref() else {
            return;
        };
        let alive = self
            .hit_test
            .pointer_targets
            .iter()
            .any(|target| Rc::ptr_eq(&target.action, active));
        if alive {
            return;
        }
        // A re-record mints a fresh action `Rc` for the same slot — the drag
        // survives while a target still claims the captured signature, exactly
        // the re-resolution `sync_active_pointer_drag_target_after_layout`
        // applies after layout. Only a slot that left the list (a retired
        // owner, a gate that took the target out) drops the drag here.
        if let Some((depth, order)) = self.hit_test.active_pointer_drag_signature
            && let Some(target) = self.hit_test.pointer_targets.iter().find(|target| {
                target.captures_drag && target.depth == depth && target.order == order
            })
        {
            self.hit_test.active_pointer_drag_target = Some(Rc::clone(&target.action));
            self.hit_test.active_pointer_drag_owner = target.owner.clone();
            self.hit_test.active_pointer_drag_dirty = Some(target.action_dirty);
            self.hit_test.active_pointer_drag_key =
                target.press_slot.as_ref().map(|slot| slot.key.clone());
            return;
        }
        let ended_drag = self.take_active_pointer_drag();
        self.clear_drag_flag_for_key(ended_drag.as_ref());
        self.clear_scrollbar_drag();
    }

    /// Ends any in-flight scrollbar-thumb drag; the thumb draws widened while
    /// dragged, so ending one schedules a re-encode to restore it and returns
    /// whether a drag was active.
    fn clear_scrollbar_drag(&mut self) -> bool {
        if let Some(drag) = self.hit_test.active_scrollbar_drag.take() {
            Self::mark_owner(&drag.owner, Dirty::PAINT);
            true
        } else {
            false
        }
    }

    pub(crate) fn register_cursor_target(&mut self, bounds: kurbo::Rect, style: CursorStyle) {
        self.register_cursor_target_style(bounds, style);
    }

    pub(crate) fn register_window_drag_region(&mut self, bounds: kurbo::Rect, env: &Environment) {
        let modal = env.get::<crate::theme::ModalInteraction>().is_some();
        self.register_retained(
            WindowDragRegionTarget {
                bounds,
                order: 0,
                modal,
            },
            bounds,
            |regs| &mut regs.window_drag_regions,
        );
    }

    pub(crate) fn register_cursor_target_style(&mut self, bounds: kurbo::Rect, style: CursorStyle) {
        self.register_retained(
            CursorTarget {
                bounds,
                style,
                owner: Weak::new(),
            },
            bounds,
            |regs| &mut regs.cursor_targets,
        );
    }

    pub(crate) fn register_hover_target(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        on_enter: Option<HoverAction>,
        on_move: Option<HoverMoveAction>,
        on_exit: Option<HoverAction>,
    ) {
        self.register_hover_target_with_handles(key, bounds, None, on_enter, on_move, on_exit);
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
    )]
    pub(crate) fn register_hover_target_with_handles(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        handles: Option<Rc<InteractionLayerHandles>>,
        on_enter: Option<HoverAction>,
        on_move: Option<HoverMoveAction>,
        on_exit: Option<HoverAction>,
    ) {
        let owner = self.registration_owner();
        let (slot, _hovering) = self.hit_test.interaction.bind_hover(&key, &owner);
        self.register_retained(
            HoverTarget {
                owner: Weak::new(),
                bounds,
                to_local: kurbo::Affine::IDENTITY,
                slot,
                handles,
                on_enter,
                on_move,
                on_exit,
            },
            bounds,
            |regs| &mut regs.hover_targets,
        );
    }

    /// Registers a press observer over `bounds` ([`PointerObserver`]): the
    /// press state of the primary pointer lands on `handles`, and no press
    /// or event is ever taken from the targets around it.
    pub(crate) fn register_pointer_observer(
        &mut self,
        bounds: kurbo::Rect,
        slot: PressSlot,
        handles: Rc<InteractionLayerHandles>,
    ) {
        self.register_retained(
            PointerObserver {
                bounds,
                to_local: kurbo::Affine::IDENTITY,
                slot,
                handles,
                owner: Weak::new(),
            },
            bounds,
            |regs| &mut regs.pointer_observers,
        );
    }

    pub(crate) fn register_hover_enter_target<F>(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        action: F,
    ) where
        F: 'static + FnMut(&Environment) -> bool,
    {
        self.register_hover_target(key, bounds, Some(Rc::new(RefCell::new(action))), None, None);
    }

    pub(crate) fn register_hover_exit_target<F>(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        action: F,
    ) where
        F: 'static + FnMut(&Environment) -> bool,
    {
        self.register_hover_target(key, bounds, None, None, Some(Rc::new(RefCell::new(action))));
    }

    pub(crate) fn register_hover_enter_exit_target<Enter, Exit>(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        on_enter: Enter,
        on_exit: Exit,
    ) where
        Enter: 'static + FnMut(&Environment) -> bool,
        Exit: 'static + FnMut(&Environment) -> bool,
    {
        self.register_hover_target(
            key,
            bounds,
            Some(Rc::new(RefCell::new(on_enter))),
            None,
            Some(Rc::new(RefCell::new(on_exit))),
        );
    }

    pub(crate) fn register_hover_move_target<F>(
        &mut self,
        key: InteractionKey,
        bounds: kurbo::Rect,
        action: F,
    ) where
        F: 'static + FnMut(kurbo::Point, &Environment) -> bool,
    {
        self.register_hover_target(key, bounds, None, Some(Rc::new(RefCell::new(action))), None);
    }

    pub(crate) fn register_scroll_target<F>(
        &mut self,
        bounds: kurbo::Rect,
        handle: crate::scroll::ScrollHandle,
        action: F,
    ) where
        F: 'static + FnMut(f32, f32, bool) -> bool,
    {
        // The registering node's cell — this call runs inside the scroll
        // node's record under its reader, so `reader_cell()` is the owner a
        // smoothed scroll tick marks.
        let scroll_owner = self.registration_owner();
        self.retained
            .bind_scroll_owner(handle.cache_key(), &scroll_owner);
        self.register_retained(
            ScrollTarget {
                bounds,
                action: Rc::new(RefCell::new(action)),
                handle,
                owner: Rc::downgrade(&scroll_owner),
                depth: self.render_depth,
                order: 0,
            },
            bounds,
            |regs| &mut regs.scroll_targets,
        );
    }

    /// Advances every scroll view's smoothed wheel scroll or programmatic
    /// run and reports whether this frame needs to run: a tick moved an
    /// offset, or a glide still has frames to go.
    ///
    /// The tick that lands a glide moves the offset onto its target and ends
    /// the glide in one step, so "still gliding" alone would leave the landed
    /// offset unrendered — the touch fling's tick reports the same pair.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the mutable borrow is required by the shared signature even though this implementation does not mutate it"
    )]
    pub(crate) fn tick_smooth_scrolls(&mut self, now: Instant) -> bool {
        let mut ticked = false;
        for target in &self.hit_test.scroll_targets {
            let before = target.handle.metrics();
            let gliding = target.handle.tick_smooth_scroll(now);
            let after = target.handle.metrics();
            let moved = before.offset_x.to_bits() != after.offset_x.to_bits()
                || before.offset_y.to_bits() != after.offset_y.to_bits();
            if moved && let Some(cell) = target.owner.upgrade() {
                cell.mark(crate::renderer::Dirty::PAINT);
            }
            ticked |= moved || gliding;
        }
        ticked
    }

    /// Whether any scroll view's smoothed wheel scroll is still gliding,
    /// without advancing it.
    pub(crate) fn has_gliding_smooth_scrolls(&self) -> bool {
        self.hit_test
            .scroll_targets
            .iter()
            .any(|target| target.handle.is_smooth_scrolling())
    }

    /// The host's touch-drag scroll parameters for this window, carried by
    /// value from `PlatformWindow::touch_scroll_config` each input
    /// dispatch — `None` where the platform supplies none.
    pub(crate) const fn set_touch_scroll_config(
        &mut self,
        config: Option<crate::platform::TouchScrollConfig>,
    ) {
        self.hit_test.touch_scroll_config = config;
    }

    /// Whether a touch press is still waiting out its touch delay.
    #[cfg(test)]
    pub(crate) const fn has_pending_pointer_press(&self) -> bool {
        self.hit_test.pending_pointer_press.is_some()
    }

    /// Whether any scroll view still moves after a touch let go of it — a
    /// fling decelerating toward rest or a stretch relaxing.
    pub(crate) const fn has_active_touch_fling(&self) -> bool {
        !self.hit_test.scroll_motions.is_empty()
    }

    /// The stretch intensities the scroll view keyed `key` shows: those of
    /// the touch drag holding it, or of its caught or running motion —
    /// zero when none does.
    pub(crate) fn touch_stretch(&self, key: usize) -> kurbo::Vec2 {
        let owns = |motion: &&ScrollMotion| motion.handle().cache_key() == key;
        let gesture = match &self.hit_test.touch_scroll {
            TouchScrollGesture::Dragging(drag) if drag.handle.cache_key() == key => {
                drag.stretch.as_ref()
            }
            TouchScrollGesture::Pending(pending) => pending
                .caught
                .iter()
                .find(owns)
                .and_then(ScrollMotion::stretch),
            TouchScrollGesture::Dragging(_) | TouchScrollGesture::Idle => None,
        };
        gesture
            .or_else(|| {
                self.hit_test
                    .scroll_motions
                    .iter()
                    .find(owns)
                    .and_then(ScrollMotion::stretch)
            })
            .map_or(kurbo::Vec2::ZERO, ScrollStretch::vector)
    }

    /// The stretch direction the scroll view `handle` draws its content
    /// with — HWUI's `mStretchDirection` — or `None` while nothing visibly
    /// stretches it.
    pub(crate) fn scroll_stretch(
        &self,
        handle: &crate::scroll::ScrollHandle,
    ) -> Option<kurbo::Vec2> {
        shown_stretch(self.touch_stretch(handle.cache_key()))
    }

    /// Advances every running scroll motion to `now`; returns whether a
    /// write or a continuation needs another frame. Each write marks its
    /// motion's `ScrollTarget` owner — looked up through the registry —
    /// not the root.
    pub(crate) fn tick_touch_scroll(&mut self, now: Instant) -> bool {
        let motions = core::mem::take(&mut self.hit_test.scroll_motions);
        let mut needs_frame = false;
        for mut motion in motions {
            // A motion whose scroll view no registered target holds any
            // more ends with it.
            let Some(owner) = self.try_scroll_target_owner(motion.handle().cache_key()) else {
                continue;
            };
            let tick = motion.tick(now);
            if tick.changed {
                Self::mark_owner(&owner, Dirty::PAINT);
            }
            if tick.running {
                self.hit_test.scroll_motions.push(motion);
            }
            needs_frame |= tick.changed || tick.running;
        }
        needs_frame
    }
}

impl<E: crate::text::TextEngine> Default for HitTestState<E> {
    fn default() -> Self {
        Self {
            activations: 0,
            embedded_input_targets: Vec::default(),
            active_embedded_target: Option::default(),
            active_embedded_click_count: core::num::NonZeroU32::MIN,
            focused_embedded_sink: Option::default(),
            focused_embedded_key: Option::default(),
            focused_embedded_binding: Option::default(),
            embedded_composing: Default::default(),
            window_blurred: Default::default(),
            native_view_occlusions: Vec::default(),
            pointer_targets: Vec::default(),
            active_pointer_target: Option::default(),
            active_pointer: Option::default(),
            active_pointer_button: Option::default(),
            pending_pointer_press: Option::default(),
            #[cfg(feature = "menu")]
            pending_context_menu_hold: Option::default(),
            keyboard_focus: Option::default(),
            keyboard_focus_owner: Weak::default(),
            keyboard_focus_binding: Option::default(),
            keyboard_focus_visible: Default::default(),
            root_key_handlers: Option::default(),
            root_key_chain_seen: Default::default(),
            bubbled_key_sinks: Vec::default(),
            active_keyboard_target: Option::default(),
            #[cfg(feature = "accessibility")]
            keyboard_activation: KeyboardActivation::default(),
            modal_interaction: Option::default(),
            active_pointer_drag_target: Option::default(),
            active_pointer_drag_owner: Weak::default(),
            active_pointer_drag_dirty: Option::default(),
            active_pointer_drag_signature: Option::default(),
            active_pointer_drag_key: Option::default(),
            #[cfg(feature = "navigation")]
            back_targets: Vec::default(),
            #[cfg(feature = "navigation")]
            system_back: SystemBackGesture::default(),
            active_scrollbar_drag: Option::default(),
            cursor_targets: Vec::default(),
            window_drag_regions: Vec::default(),
            window_drag_requested: false,
            hover_targets: Vec::default(),
            pointer_observers: Vec::default(),
            drop_targets: Vec::default(),
            active_drag: Option::default(),
            os_file_drag: Option::default(),
            #[cfg(feature = "menu")]
            context_menu_targets: Vec::default(),
            interaction: InteractionEngine::default(),
            active_press_bounds: Option::default(),
            active_press_origin: Option::default(),
            pointer_position: Option::default(),
            pointer_press_origin: Option::default(),
            scroll_targets: Vec::default(),
            touch_scroll_config: Option::default(),
            input_conventions: crate::platform::InputConventions::for_platform(
                crate::platform::ScrollPlatform::native(),
            ),
            multi_click: MultiClickTracker::default(),
            clipboard_read: system_clipboard_read(),
            trackpad_scroll_contact: false,
            #[cfg(any(hydrolysis_canvas, hydrolysis_gpu))]
            paste_queues: std::collections::HashMap::default(),
            paste_shortcut_keys: Vec::default(),
            touch_scroll: TouchScrollGesture::default(),
            scroll_motions: Vec::default(),
            traversal_anchor: Option::default(),
            focus_dropped_this_frame: Default::default(),
            modifiers: Modifiers::default(),
            gesture_regions: Vec::default(),
            gesture_occluders: Vec::default(),
            window_bounds: kurbo::Rect::default(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for ScrollTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            action: self.action.clone(),
            handle: self.handle.clone(),
            owner: self.owner.clone(),
            depth: self.depth,
            order: self.order,
        }
    }
}

impl<E: crate::text::TextEngine> Clone for HoverTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            to_local: self.to_local,
            slot: self.slot.clone(),
            handles: self.handles.clone(),
            on_enter: self.on_enter.clone(),
            on_move: self.on_move.clone(),
            on_exit: self.on_exit.clone(),
            owner: self.owner.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for CursorTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            style: self.style,
            owner: self.owner.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for ScrollbarDrag<E> {
    fn clone(&self) -> Self {
        Self {
            key: self.key,
            grab: self.grab,
            owner: self.owner.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for PointerTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            to_local: self.to_local,
            captures_drag: self.captures_drag,
            action_dirty: self.action_dirty,
            depth: self.depth,
            order: self.order,
            press_slot: self.press_slot.clone(),
            owners: self.owners.clone(),
            owner: self.owner.clone(),
            interaction: self.interaction.clone(),
            action: self.action.clone(),
            track: self.track.clone(),
            keyboard_step: self.keyboard_step.clone(),
            press_filter: self.press_filter.clone(),
            keyboard_focusable: self.keyboard_focusable,
            modal: self.modal,
            key_handlers: self.key_handlers.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for DropTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            owner: self.owner.clone(),
            key: self.key,
            env: self.env.clone(),
            destination: self.destination.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> kurbo::Rect {
        kurbo::Rect::new(x0, y0, x1, y1)
    }

    #[test]
    fn cursor_style_falls_back_to_arrow_outside_all_targets() {
        let state = HitTestState::<crate::text::ParleyEngine>::default();
        assert_eq!(
            state.cursor_style_at(kurbo::Point::new(5.0, 5.0)),
            CursorStyle::Arrow
        );
    }

    #[test]
    fn cursor_style_prefers_the_last_registered_target() {
        let mut state = HitTestState::<crate::text::ParleyEngine>::default();
        state.cursor_targets.push(CursorTarget {
            bounds: rect(0.0, 0.0, 100.0, 100.0),
            style: CursorStyle::PointingHand,
            owner: Weak::new(),
        });
        state.cursor_targets.push(CursorTarget {
            bounds: rect(25.0, 25.0, 75.0, 75.0),
            style: CursorStyle::IBeam,
            owner: Weak::new(),
        });

        // Inside both: the later (topmost-drawn) target wins.
        assert_eq!(
            state.cursor_style_at(kurbo::Point::new(50.0, 50.0)),
            CursorStyle::IBeam
        );
        // Inside only the first.
        assert_eq!(
            state.cursor_style_at(kurbo::Point::new(10.0, 10.0)),
            CursorStyle::PointingHand
        );
    }

    #[test]
    fn cursor_target_propagates_hovered_bounds_for_non_text_targets() {
        let mut state = HitTestState::<crate::text::ParleyEngine>::default();
        let link_bounds = rect(12.0, 24.0, 132.0, 56.0);
        let text_bounds = rect(40.0, 30.0, 90.0, 48.0);
        state.cursor_targets.push(CursorTarget {
            bounds: link_bounds,
            style: CursorStyle::PointingHand,
            owner: Weak::new(),
        });
        state.cursor_targets.push(CursorTarget {
            bounds: text_bounds,
            style: CursorStyle::IBeam,
            owner: Weak::new(),
        });

        assert_eq!(
            state.cursor_target_at(kurbo::Point::new(2.0, 2.0)),
            (CursorStyle::Arrow, None)
        );
        assert_eq!(
            state.cursor_target_at(kurbo::Point::new(20.0, 35.0)),
            (CursorStyle::PointingHand, Some(link_bounds))
        );
        assert_eq!(
            state.cursor_target_at(kurbo::Point::new(60.0, 40.0)),
            (CursorStyle::IBeam, Some(text_bounds))
        );
    }
}
