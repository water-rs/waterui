//! The view that hosts content laid out by Rust.
//!
//! # Safety
//!
//! The `unsafe` here defines an `NSView` subclass and forwards to `NSView`'s
//! own implementation of each method it overrides. Every override has the
//! signature `NSView` declares, and `AppKit` calls them on the main thread;
//! `isFlipped` may be asked from any thread and answers a constant.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::ptr;
use std::rc::Rc;

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityCustomAction, NSAccessibilityElement,
    NSAccessibilityFrameInView, NSAccessibilityGroupRole, NSAccessibilityUnknownRole, NSButton,
    NSControl, NSDragOperation, NSDraggingInfo, NSEvent, NSScreen, NSTrackingArea,
    NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{
    NSArray, NSEdgeInsets, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

use super::drag_drop::{DragInfo, DropHandlers};
use crate::accessibility::ChildElement;
use crate::callback::guarded;
use crate::geometry::{EdgeInsets, MeasureProposal, Point, Rect, Size};
use crate::keys::{self, KeyEvent};
use crate::pointer::{PointerEvent, PointerEvents};
use waterui_contract::contract_violation;

use crate::response::{ReportsResponse, ResponseGeometry};
use crate::visibility::VisibilityEmitter;

/// What a [`HostView`]'s hit-test handler decides for a point.
#[derive(Debug, Clone)]
pub enum HitTest {
    /// Whatever `AppKit` would decide: the deepest subview under the point,
    /// or the host view itself.
    Default,
    /// Nothing here: the event goes to whatever lies beneath the host view.
    Pass,
    /// Whatever `AppKit` would decide, except the host view itself: a
    /// container's own hits belong to whatever lies beneath it.
    PassIfSelf,
    /// This view receives the event.
    View(Retained<NSView>),
}

type LayoutHandler = Rc<dyn Fn(&HostView)>;
type ResizeHandler = Rc<dyn Fn(&HostView, Size)>;
type HitTestHandler = Rc<dyn Fn(&HostView, Point) -> HitTest>;
type WindowHandler = Rc<dyn Fn(&HostView)>;
type MeasureHandler = Rc<dyn Fn(&HostView, MeasureProposal) -> Size>;
type PrimaryContentHandler = Rc<dyn Fn(&HostView) -> Option<Retained<NSView>>>;
type ScrollSurfaceHandler = Rc<dyn Fn(&HostView) -> Vec<Retained<NSView>>>;
type HiddenHandler = Rc<dyn Fn(&HostView, bool)>;
type MouseHandler = Rc<dyn Fn(&HostView, &NSEvent)>;
type PointerHandler = Rc<dyn Fn(&HostView, PointerEvent) -> bool>;
type KeyHandler = Rc<dyn Fn(&HostView, &KeyEvent) -> bool>;
type RightMouseHandler = Rc<dyn Fn(&HostView, &NSEvent)>;
/// The handler `accessibilityPerformPress` calls; its answer is whether
/// the press was handled.
type AccessibilityPressHandler = Rc<dyn Fn(&HostView) -> bool>;

/// The handlers a [`HostView`] calls.
#[derive(Default)]
pub struct HostViewIvars {
    layout: RefCell<Option<LayoutHandler>>,
    resize: RefCell<Option<ResizeHandler>>,
    hit_test: RefCell<Option<HitTestHandler>>,
    window: RefCell<Option<WindowHandler>>,
    superview: RefCell<Option<WindowHandler>>,
    measure: RefCell<Option<MeasureHandler>>,
    primary_content: RefCell<Option<PrimaryContentHandler>>,
    scroll_surface_candidates: RefCell<Option<ScrollSurfaceHandler>>,
    hidden: RefCell<Option<HiddenHandler>>,
    mouse_down: RefCell<Option<MouseHandler>>,
    mouse_dragged: RefCell<Option<MouseHandler>>,
    mouse_up: RefCell<Option<MouseHandler>>,
    drop: RefCell<Option<Rc<DropHandlers>>>,
    pointer: RefCell<Option<PointerHandler>>,
    /// Which pointer events the pointer handler wants.
    pointer_events: Cell<PointerEvents>,
    /// Whether the pointer is currently over the view.
    pointer_inside: Cell<bool>,
    /// The tracking area serving the pointer handler, recreated by
    /// `updateTrackingAreas`.
    tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
    key: RefCell<Option<KeyHandler>>,
    right_mouse: RefCell<Option<RightMouseHandler>>,
    /// `accessibilityPerformPress` — installed when the mounted content is
    /// operable through an assistive client's press action.
    accessibility_press: RefCell<Option<AccessibilityPressHandler>>,
    /// `accessibilityPerformIncrement` — installed by `.a11y_adjustable(...)`.
    accessibility_increment: RefCell<Option<AccessibilityPressHandler>>,
    /// `accessibilityPerformDecrement` — installed by `.a11y_adjustable(...)`.
    accessibility_decrement: RefCell<Option<AccessibilityPressHandler>>,
    /// When set, unset accessibility properties (`accessibilityLabel`,
    /// `accessibilityValue`, `accessibilityHelp`, `accessibilityCustomActions`)
    /// fall back to `primary_content`.
    delegates_accessibility_to_primary: Cell<bool>,
    /// `viewDidChangeBackingProperties` subscribers — backing-scale changes.
    backing_changed: RefCell<Option<WindowHandler>>,
    /// How the parent layout placed this view, and the response
    /// rectangle `accessibilityFrame` reports.
    geometry: ResponseGeometry,
    /// Whether the view's own content is laid out against its bounds — the
    /// answer to "does this view manage its own safe area".
    manages_safe_area: std::cell::Cell<bool>,
    /// Whether this view declares itself a fill — the color, gradient and
    /// material leaves do — through `cocoaUiIsFill`. `AppKit` has no
    /// keyboard region; the answer is kept for sibling parity.
    is_fill: std::cell::Cell<bool>,
    /// Which `BackgroundLayout` child slot this fixed-container host was
    /// rendered as, when a `register_view` claim marked it.
    background_slot: std::cell::Cell<Option<usize>>,
    /// Whether the Auto Layout width is tracked for intrinsic size; see
    /// [`set_intrinsic_auto_layout`](HostView::set_intrinsic_auto_layout).
    intrinsic_auto_layout: std::cell::Cell<bool>,
    /// The width the intrinsic-content-size query was last invalidated for.
    last_auto_layout_width: std::cell::Cell<f64>,
    /// The instance-owned visibility event: fires when this view's hidden,
    /// alpha, frame, bounds, window or superview state changes so
    /// subscribed descendants re-check presentation visibility.
    emitter: VisibilityEmitter,
    /// The capturable surface the mounted leaf stored on this view.
    capturable: crate::capture::CapturableSlot,
    /// One-way ghost mark: a retired host and its subtree are pure visuals —
    /// outside hit testing, accessibility and focus. Not a handler slot, so
    /// `clear_handlers` cannot revoke it.
    retired: Cell<bool>,
    /// Whether `.a11y_hidden(true)` hides this host and its descendant views
    /// from `AppKit` accessibility.
    accessibility_hidden: Cell<bool>,
    /// When set, an empty `accessibilityTitle` falls back to the combined
    /// text of visible descendant labels and accessible elements.
    combines_accessibility_title: Cell<bool>,
    /// Whether the host merges its descendants' accessibility into itself —
    /// `AccessibilityChildren::Combine` semantics for any role
    /// (water-rs/waterui#4385).
    combines_accessibility_children: Cell<bool>,
    /// Whether `.a11y_children(ExcludeDescendants)` hides accessibility
    /// children on this host.
    excludes_accessibility_children: Cell<bool>,
    /// Whether this host assigned the default `AXGroup` role to expose custom
    /// child accessibility elements (cleared if children later become empty).
    assigned_default_group_role: Cell<bool>,
    /// Logical child accessibility elements published by self-drawn content
    /// (such as a canvas), in navigation order.
    custom_accessibility_children: RefCell<Vec<Retained<AccessibleChildElement>>>,
    /// Stable child lookup by element id so updates reuse existing
    /// `NSAccessibilityElement` instances and preserve assistive focus.
    custom_accessibility_children_by_id: RefCell<HashMap<u64, Retained<AccessibleChildElement>>>,
}

impl fmt::Debug for HostViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostViewIvars")
            .field("layout", &self.layout.borrow().is_some())
            .field("resize", &self.resize.borrow().is_some())
            .field("hit_test", &self.hit_test.borrow().is_some())
            .field("window", &self.window.borrow().is_some())
            .field("superview", &self.superview.borrow().is_some())
            .field(
                "scroll_surface_candidates",
                &self.scroll_surface_candidates.borrow().is_some(),
            )
            .field("primary_content", &self.primary_content.borrow().is_some())
            .field("hidden", &self.hidden.borrow().is_some())
            .field("mouse_down", &self.mouse_down.borrow().is_some())
            .field("mouse_dragged", &self.mouse_dragged.borrow().is_some())
            .field("mouse_up", &self.mouse_up.borrow().is_some())
            .field("drop", &self.drop.borrow().is_some())
            .field("backing_changed", &self.backing_changed.borrow().is_some())
            .field("last_auto_layout_width", &self.last_auto_layout_width.get())
            .field("measure", &self.measure.borrow().is_some())
            .field("manages_safe_area", &self.manages_safe_area.get())
            .field("is_fill", &self.is_fill.get())
            .field("background_slot", &self.background_slot.get())
            .field("intrinsic_auto_layout", &self.intrinsic_auto_layout.get())
            .field("pointer", &self.pointer.borrow().is_some())
            .field("pointer_events", &self.pointer_events.get())
            .field("pointer_inside", &self.pointer_inside.get())
            .field("tracking_area", &self.tracking_area.borrow().is_some())
            .field("key", &self.key.borrow().is_some())
            .field("geometry", &self.geometry)
            .field("right_mouse", &self.right_mouse.borrow().is_some())
            .field(
                "accessibility_press",
                &self.accessibility_press.borrow().is_some(),
            )
            .field(
                "accessibility_increment",
                &self.accessibility_increment.borrow().is_some(),
            )
            .field(
                "accessibility_decrement",
                &self.accessibility_decrement.borrow().is_some(),
            )
            .field(
                "delegates_accessibility_to_primary",
                &self.delegates_accessibility_to_primary.get(),
            )
            .field("capturable", &self.capturable.get().is_some())
            .field("emitter", &self.emitter)
            .field("retired", &self.retired.get())
            .field("accessibility_hidden", &self.accessibility_hidden.get())
            .field(
                "combines_accessibility_title",
                &self.combines_accessibility_title.get(),
            )
            .field(
                "combines_accessibility_children",
                &self.combines_accessibility_children.get(),
            )
            .field(
                "excludes_accessibility_children",
                &self.excludes_accessibility_children.get(),
            )
            .field(
                "assigned_default_group_role",
                &self.assigned_default_group_role.get(),
            )
            .field(
                "custom_accessibility_children",
                &self.custom_accessibility_children.borrow().len(),
            )
            .field(
                "custom_accessibility_children_by_id",
                &self.custom_accessibility_children_by_id.borrow().len(),
            )
            .finish()
    }
}

define_class!(
    // SAFETY: `NSView` asks a subclass to initialize through its designated
    // initializer, which `HostView::new` does, and the class does not
    // implement `Drop`.
    #[unsafe(super(NSView))]
    #[name = "CocoaUiHostView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = HostViewIvars]
    #[derive(Debug)]
    /// A layer-backed view whose layout, resizing and hit testing are Rust
    /// closures.
    ///
    /// Its coordinates are flipped: the origin is the top-left corner and `y`
    /// grows downward, as on iOS. Place subviews from the layout handler,
    /// which runs whenever `AppKit` lays the view out.
    pub struct HostView;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSView` subclass.
    unsafe impl NSObjectProtocol for HostView {}

    impl HostView {
        // SAFETY: see the module safety note.
        #[unsafe(method(isFlipped))]
        fn is_flipped_override(&self) -> bool {
            true
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(layout))]
        fn layout_override(&self) {
            guarded("HostView layout", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), layout] };
                self.ivars().geometry.commit(self);
                let handler = self.ivars().layout.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.track_intrinsic_width();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(viewDidMoveToSuperview))]
        fn view_did_move_to_superview_override(&self) {
            guarded("HostView viewDidMoveToSuperview", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), viewDidMoveToSuperview] };
                let handler = self.ivars().superview.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(fittingSize))]
        fn fitting_size_override(&self) -> NSSize {
            guarded("HostView fittingSize", || {
                if let Some(handler) = self.ivars().measure.borrow().clone() {
                    return handler(self, MeasureProposal::UNBOUNDED).into();
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), fittingSize] }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size_override(&self) -> NSSize {
            guarded("HostView intrinsicContentSize", || {
                if let Some(handler) = self.ivars().measure.borrow().clone() {
                    let intrinsic = handler(self, MeasureProposal::UNBOUNDED);
                    // Under Auto Layout the width is the parent's constraint,
                    // so the intrinsic height must be measured against it.
                    if self.ivars().intrinsic_auto_layout.get()
                        && !self.translatesAutoresizingMaskIntoConstraints()
                        && self.bounds().size.width > 0.0
                    {
                        let constrained = handler(
                            self,
                            MeasureProposal::width(self.bounds().size.width),
                        );
                        return NSSize::new(intrinsic.width, constrained.height);
                    }
                    return intrinsic.into();
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), intrinsicContentSize] }
            })
        }

        // SAFETY: see the module safety note. Exposed under a `cocoaUi`
        // selector for the sibling backend's safe-area rules; it reads an
        // ivar and performs no layout.
        #[unsafe(method(cocoaUiManagesSafeArea))]
        fn manages_safe_area_override(&self) -> bool {
            self.ivars().manages_safe_area.get()
        }

        // SAFETY: see the module safety note. Exposed under a `cocoaUi`
        // selector for the sibling backend's fill detection; it reads an
        // ivar and performs no layout.
        #[unsafe(method(cocoaUiIsFill))]
        fn is_fill_override(&self) -> bool {
            self.ivars().is_fill.get()
        }

        // SAFETY: see the module safety note. Exposed under a `cocoaUi`
        // selector for the sibling backend's primary-content chain.
        #[unsafe(method_id(cocoaUiPrimaryContent))]
        fn primary_content_override(&self) -> Option<Retained<NSView>> {
            let handler = self.ivars().primary_content.borrow().clone();
            handler.and_then(|handler| handler(self))
        }

        // SAFETY: see the module safety note. Exposed under a `cocoaUi`
        // selector for the sibling backend's scroll-surface search.
        #[unsafe(method_id(cocoaUiScrollSurfaceCandidates))]
        fn scroll_surface_candidates_override(&self) -> Retained<NSArray<NSView>> {
            let handler = self.ivars().scroll_surface_candidates.borrow().clone();
            NSArray::from_retained_slice(&handler.map_or_else(Vec::new, |handler| handler(self)))
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size_override(&self, new_size: NSSize) {
            guarded("HostView setFrameSize:", || {
                let old_size = self.frame().size;
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setFrameSize: new_size] };
                if old_size == new_size {
                    return;
                }
                let handler = self.ivars().resize.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, new_size.into());
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setFrameOrigin:))]
        fn set_frame_origin_override(&self, new_origin: NSPoint) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), setFrameOrigin: new_origin] };
            guarded("HostView setFrameOrigin: visibility emit", || {
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setBoundsSize:))]
        fn set_bounds_size_override(&self, new_size: NSSize) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), setBoundsSize: new_size] };
            guarded("HostView setBoundsSize: visibility emit", || {
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setBoundsOrigin:))]
        fn set_bounds_origin_override(&self, new_origin: NSPoint) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), setBoundsOrigin: new_origin] };
            guarded("HostView setBoundsOrigin: visibility emit", || {
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setAlphaValue:))]
        fn set_alpha_value_override(&self, alpha: f64) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), setAlphaValue: alpha] };
            guarded("HostView setAlphaValue: visibility emit", || {
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setHidden:))]
        fn set_hidden_override(&self, hidden: bool) {
            guarded("HostView setHidden:", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setHidden: hidden] };
                let handler = self.ivars().hidden.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, hidden);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window_override(&self) {
            guarded("HostView viewDidMoveToWindow", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), viewDidMoveToWindow] };
                let handler = self.ivars().window.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseDown:))]
        fn mouse_down_override(&self, event: &NSEvent) {
            guarded("HostView mouseDown:", || {
                let handler = self.ivars().mouse_down.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, event);
                } else {
                    // SAFETY: see the module safety note.
                    let _: () = unsafe { msg_send![super(self), mouseDown: event] };
                }
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged_override(&self, event: &NSEvent) {
            guarded("HostView mouseDragged:", || {
                let handler = self.ivars().mouse_dragged.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, event);
                } else {
                    // SAFETY: see the module safety note.
                    let _: () = unsafe { msg_send![super(self), mouseDragged: event] };
                }
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseUp:))]
        fn mouse_up_override(&self, event: &NSEvent) {
            guarded("HostView mouseUp:", || {
                let handler = self.ivars().mouse_up.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, event);
                } else {
                    // SAFETY: see the module safety note.
                    let _: () = unsafe { msg_send![super(self), mouseUp: event] };
                }
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered_override(
            &self,
            sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> NSDragOperation {
            guarded("HostView draggingEntered:", || {
                self.ivars().drop.borrow().clone().map_or_else(
                    // SAFETY: see the module safety note.
                    || unsafe { msg_send![super(self), draggingEntered: sender] },
                    |handlers| {
                        let location = self
                            .convertPoint_fromView(sender.draggingLocation(), None)
                            .into();
                        (handlers.entered)(&DragInfo::new(sender, location))
                    },
                )
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated_override(
            &self,
            sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> NSDragOperation {
            guarded("HostView draggingUpdated:", || {
                self.ivars().drop.borrow().clone().map_or_else(
                    // SAFETY: see the module safety note.
                    || unsafe { msg_send![super(self), draggingUpdated: sender] },
                    |handlers| {
                        let location = self
                            .convertPoint_fromView(sender.draggingLocation(), None)
                            .into();
                        (handlers.updated)(&DragInfo::new(sender, location))
                    },
                )
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(draggingExited:))]
        fn dragging_exited_override(&self, sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
            guarded("HostView draggingExited:", || {
                if let Some(handlers) = self.ivars().drop.borrow().clone() {
                    if let Some(sender) = sender {
                        let location = self
                            .convertPoint_fromView(sender.draggingLocation(), None)
                            .into();
                        (handlers.exited)(&DragInfo::new(sender, location));
                    }
                } else {
                    // SAFETY: see the module safety note.
                    let _: () = unsafe { msg_send![super(self), draggingExited: sender] };
                }
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation_override(
            &self,
            sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> bool {
            guarded("HostView performDragOperation:", || {
                self.ivars().drop.borrow().clone().map_or_else(
                    // SAFETY: see the module safety note.
                    || unsafe { msg_send![super(self), performDragOperation: sender] },
                    |handlers| {
                        let location = self
                            .convertPoint_fromView(sender.draggingLocation(), None)
                            .into();
                        (handlers.perform)(&DragInfo::new(sender, location))
                    },
                )
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            guarded("HostView viewDidChangeBackingProperties", || {
                // SAFETY: see the module safety note.
                let _: () =
                    unsafe { msg_send![super(self), viewDidChangeBackingProperties] };
                let handler = self.ivars().backing_changed.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
            });
        }

        // SAFETY: see the module safety note. A retired host answers nil
        // before any handler — the ghost keeps no hit-test membership.
        #[unsafe(method_id(hitTest:))]
        fn hit_test_override(&self, point: NSPoint) -> Option<Retained<NSView>> {
            guarded("HostView hitTest:", || {
                if self.ivars().retired.get() {
                    return None;
                }
                let handler = self.ivars().hit_test.borrow().clone();
                match handler.map_or(HitTest::Default, |handler| handler(self, point.into())) {
                    // SAFETY: see the module safety note.
                    HitTest::Default => unsafe { msg_send![super(self), hitTest: point] },
                    HitTest::Pass => None,
                    HitTest::PassIfSelf => {
                        let this: &NSView = self;
                        // SAFETY: see the module safety note.
                        let hit: Option<Retained<NSView>> =
                            unsafe { msg_send![super(self), hitTest: point] };
                        hit.filter(|hit| !ptr::eq(&raw const **hit, this))
                    }
                    HitTest::View(view) => Some(view),
                }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas_override(&self) {
            guarded("HostView updateTrackingAreas", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
                if let Some(area) = self.ivars().tracking_area.replace(None) {
                    self.removeTrackingArea(&area);
                }
                let events = self.ivars().pointer_events.get();
                if events == PointerEvents::NONE || self.ivars().pointer.borrow().is_none() {
                    return;
                }
                let mut options = NSTrackingAreaOptions::ActiveInKeyWindow
                    | NSTrackingAreaOptions::InVisibleRect;
                if events.wants(PointerEvent::Entered) || events.wants(PointerEvent::Exited) {
                    options |= NSTrackingAreaOptions::MouseEnteredAndExited;
                }
                if events.wants(PointerEvent::Moved(Point::ZERO)) {
                    options |= NSTrackingAreaOptions::MouseMoved;
                }
                if events.wants(PointerEvent::CursorUpdate) {
                    options |= NSTrackingAreaOptions::CursorUpdate;
                }
                // SAFETY: `self` owns the area until `updateTrackingAreas`
                // removes it, and the options describe it.
                let area = unsafe {
                    NSTrackingArea::initWithRect_options_owner_userInfo(
                        NSTrackingArea::alloc(),
                        NSRect::ZERO,
                        options,
                        Some(AsRef::<objc2::runtime::AnyObject>::as_ref(self)),
                        None,
                    )
                };
                self.addTrackingArea(&area);
                self.ivars().tracking_area.replace(Some(area));
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered_override(&self, event: &NSEvent) {
            guarded("HostView mouseEntered:", || {
                self.ivars().pointer_inside.set(true);
                self.deliver_pointer(PointerEvent::Entered, event);
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved_override(&self, event: &NSEvent) {
            guarded("HostView mouseMoved:", || {
                // SAFETY: `event` is a live mouse event.
                let point = self.convertPoint_fromView(event.locationInWindow(), None);
                self.deliver_pointer(PointerEvent::Moved(point.into()), event);
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(mouseExited:))]
        fn mouse_exited_override(&self, event: &NSEvent) {
            guarded("HostView mouseExited:", || {
                self.ivars().pointer_inside.set(false);
                self.deliver_pointer(PointerEvent::Exited, event);
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(cursorUpdate:))]
        fn cursor_update_override(&self, event: &NSEvent) {
            guarded("HostView cursorUpdate:", || {
                if self.deliver_pointer(PointerEvent::CursorUpdate, event) {
                    return;
                }
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), cursorUpdate: event] };
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(keyDown:))]
        fn key_down_override(&self, event: &NSEvent) {
            guarded("HostView keyDown:", || {
                let handler = self.ivars().key.borrow().clone();
                let key = keys::key_event(event);
                if handler.is_some_and(|handler| handler(self, &key)) {
                    return;
                }
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            });
        }

        // SAFETY: see the module safety note. Overriding the method is what
        // puts `AXPress` in the element's action list — `AppKit` detects the
        // override when an assistive client asks for `AXActions`.
        #[unsafe(method(accessibilityPerformPress))]
        fn accessibility_perform_press_override(&self) -> bool {
            guarded("HostView accessibilityPerformPress", || {
                let handler = self.ivars().accessibility_press.borrow().clone();
                if let Some(handler) = handler {
                    return handler(self);
                }
                if self.ivars().combines_accessibility_children.get()
                    && let Some(target) = self.single_pressable_descendant()
                {
                    return Self::perform_descendant_press(&target);
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityPerformPress] }
            })
        }

        // SAFETY: see the module safety note. Advertised via
        // `isAccessibilitySelectorAllowed:` only when an increment handler is
        // installed.
        #[unsafe(method(accessibilityPerformIncrement))]
        fn accessibility_perform_increment_override(&self) -> bool {
            guarded("HostView accessibilityPerformIncrement", || {
                let handler = self.ivars().accessibility_increment.borrow().clone();
                if let Some(handler) = handler {
                    return handler(self);
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityPerformIncrement] }
            })
        }

        // SAFETY: see the module safety note. Advertised via
        // `isAccessibilitySelectorAllowed:` only when a decrement handler is
        // installed.
        #[unsafe(method(accessibilityPerformDecrement))]
        fn accessibility_perform_decrement_override(&self) -> bool {
            guarded("HostView accessibilityPerformDecrement", || {
                let handler = self.ivars().accessibility_decrement.borrow().clone();
                if let Some(handler) = handler {
                    return handler(self);
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityPerformDecrement] }
            })
        }

        // SAFETY: see the module safety note. When wrapping a non-`HostView`
        // leaf for `.a11y_adjustable(...)`, forward unset value/help queries
        // to the wrapped primary view so inner modifiers remain live on the
        // host element.
        #[unsafe(method_id(accessibilityValue))]
        fn accessibility_value_override(&self) -> Option<Retained<objc2::runtime::AnyObject>> {
            guarded("HostView accessibilityValue", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<objc2::runtime::AnyObject>> =
                    unsafe { msg_send![super(self), accessibilityValue] };
                if !self.ivars().delegates_accessibility_to_primary.get() || inherited.is_some() {
                    return inherited;
                }
                self.primary_accessibility_target()
                    .and_then(|child| ProtocolObject::<dyn NSAccessibility>::from_ref(&*child).accessibilityValue())
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityHelp))]
        fn accessibility_help_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityHelp", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityHelp] };
                if !self.ivars().delegates_accessibility_to_primary.get()
                    || inherited.as_ref().is_some_and(|help| !help.is_empty())
                {
                    return inherited;
                }
                self.primary_accessibility_target()
                    .and_then(|child| ProtocolObject::<dyn NSAccessibility>::from_ref(&*child).accessibilityHelp())
                    .or(inherited)
            })
        }

        // SAFETY: see the module safety note. A retired, accessibility-hidden,
        // child-excluding, or child-combining host reports no standalone
        // accessibility children; a host with custom logical children exposes
        // those elements in order.
        #[unsafe(method_id(accessibilityChildren))]
        fn accessibility_children_override(
            &self,
        ) -> Option<Retained<NSArray<AnyObject>>> {
            guarded("HostView accessibilityChildren", || {
                if self.ivars().retired.get()
                    || self.ivars().accessibility_hidden.get()
                    || self.ivars().combines_accessibility_children.get()
                    || self.ivars().excludes_accessibility_children.get()
                {
                    return Some(NSArray::new());
                }
                let custom = self.ivars().custom_accessibility_children.borrow();
                if !custom.is_empty() {
                    let elements: Vec<Retained<AnyObject>> = custom
                        .iter()
                        .map(|child| {
                            Retained::into_super(Retained::into_super(child.clone())).into()
                        })
                        .collect();
                    return Some(NSArray::from_retained_slice(&elements));
                }
                drop(custom);
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityChildren] }
            })
        }

        // SAFETY: see the module safety note. When custom child accessibility
        // elements are active, hit-test against their logical bounds in reverse
        // (topmost-first) order so assistive pointer tracking reaches individual
        // canvas items.
        #[unsafe(method_id(accessibilityHitTest:))]
        fn accessibility_hit_test_override(&self, point: NSPoint) -> Option<Retained<AnyObject>> {
            guarded("HostView accessibilityHitTest:", || {
                if !self.ivars().retired.get()
                    && !self.ivars().accessibility_hidden.get()
                    && !self.ivars().combines_accessibility_children.get()
                    && !self.ivars().excludes_accessibility_children.get()
                {
                    let custom = self.ivars().custom_accessibility_children.borrow();
                    if !custom.is_empty()
                        && let Some(window) = self.window()
                    {
                        let window_point = window.convertPointFromScreen(point);
                        let local = self.convertPoint_fromView(window_point, None);
                        if let Some(child) = custom.iter().rev().find(|child| {
                            let rect = child.ivars().local_frame.get();
                            local.x >= rect.origin.x
                                && local.x <= rect.origin.x + rect.size.width
                                && local.y >= rect.origin.y
                                && local.y <= rect.origin.y + rect.size.height
                        }) {
                            return Some(
                                Retained::into_super(Retained::into_super(child.clone())).into(),
                            );
                        }
                    }
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityHitTest: point] }
            })
        }

        // SAFETY: see the module safety note. A retired or accessibility-hidden
        // host is not an accessibility element.
        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element_override(&self) -> Bool {
            if self.ivars().retired.get() || self.ivars().accessibility_hidden.get() {
                return Bool::NO;
            }
            // SAFETY: see the module safety note.
            unsafe { msg_send![super(self), isAccessibilityElement] }
        }

        // SAFETY: see the module safety note. An explicit label set on the
        // host wins; a delegating wrapper forwards to its primary child; a
        // combining host otherwise announces its descendants' labels merged in
        // reading order.
        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityLabel", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityLabel] };
                if inherited.as_ref().is_some_and(|label| !label.is_empty()) {
                    return inherited;
                }
                if self.ivars().delegates_accessibility_to_primary.get()
                    && let Some(label) = self.primary_accessibility_target().and_then(|child| {
                        ProtocolObject::<dyn NSAccessibility>::from_ref(&*child)
                            .accessibilityLabel()
                    })
                    && !label.is_empty()
                {
                    return Some(label);
                }
                if self.ivars().combines_accessibility_children.get() {
                    return self.combined_accessibility_label();
                }
                inherited
            })
        }

        // SAFETY: see the module safety note. A delegating wrapper forwards
        // unset custom actions from its primary child; a combining host merges
        // its pressable descendants' actions so nested controls remain
        // reachable after the descendants are folded.
        #[unsafe(method_id(accessibilityCustomActions))]
        fn accessibility_custom_actions_override(
            &self,
        ) -> Option<Retained<NSArray<NSAccessibilityCustomAction>>> {
            guarded("HostView accessibilityCustomActions", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSArray<NSAccessibilityCustomAction>>> =
                    unsafe { msg_send![super(self), accessibilityCustomActions] };
                let base = if self.ivars().delegates_accessibility_to_primary.get()
                    && inherited.as_ref().is_none_or(|actions| actions.is_empty())
                {
                    self.primary_accessibility_target()
                        .and_then(|child| {
                            ProtocolObject::<dyn NSAccessibility>::from_ref(&*child)
                                .accessibilityCustomActions()
                        })
                        .or(inherited)
                } else {
                    inherited
                };
                if !self.ivars().combines_accessibility_children.get() {
                    return base;
                }
                Some(self.merged_accessibility_custom_actions(base.as_deref()))
            })
        }

        // SAFETY: see the module safety note. When combining descendant
        // titles (for example an `AXHeading` wrapping a `Label` host), an
        // explicit title set on the host still wins.
        #[unsafe(method_id(accessibilityTitle))]
        fn accessibility_title_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityTitle", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityTitle] };
                if !self.ivars().combines_accessibility_title.get()
                    || inherited.as_ref().is_some_and(|title| !title.is_empty())
                {
                    return inherited;
                }
                self.combined_accessibility_title()
            })
        }

        // SAFETY: see the module safety note. A retired host refuses first
        // responder — the ghost keeps no focus membership.
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder_override(&self) -> Bool {
            if self.ivars().retired.get() {
                return Bool::NO;
            }
            // SAFETY: see the module safety note.
            unsafe { msg_send![super(self), acceptsFirstResponder] }
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame_override(&self) -> NSRect {
            guarded("HostView accessibilityFrame", || {
                self.ivars()
                    .geometry
                    .accessibility_frame(self)
                    // SAFETY: see the module safety note.
                    .unwrap_or_else(|| unsafe { msg_send![super(self), accessibilityFrame] })
            })
        }

        // SAFETY: see the module safety note. The override above puts
        // `AXPress` on every host that is an accessibility element; the
        // action is allowed only while a press handler is installed (or while
        // combining children around a single pressable descendant), so a host
        // that is an element for another reason advertises no press it cannot
        // perform.
        #[unsafe(method(isAccessibilitySelectorAllowed:))]
        fn is_accessibility_selector_allowed_override(&self, selector: Sel) -> bool {
            guarded("HostView isAccessibilitySelectorAllowed:", || {
                if selector == sel!(accessibilityPerformPress) {
                    return self.has_accessibility_press_action();
                }
                if selector == sel!(accessibilityPerformIncrement) {
                    return self.ivars().accessibility_increment.borrow().is_some();
                }
                if selector == sel!(accessibilityPerformDecrement) {
                    return self.ivars().accessibility_decrement.borrow().is_some();
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), isAccessibilitySelectorAllowed: selector] }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down_override(&self, event: &NSEvent) {
            guarded("HostView rightMouseDown:", || {
                let handler = self.ivars().right_mouse.borrow().clone();
                if let Some(handler) = handler {
                    handler(self, event);
                    return;
                }
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), rightMouseDown: event] };
            });
        }
    }
);

impl ReportsResponse for HostView {
    fn response_geometry(&self) -> &ResponseGeometry {
        &self.ivars().geometry
    }
}

impl HostView {
    /// A host view occupying `frame` in its future superview's coordinates.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, frame: Rect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(HostViewIvars::default());
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        let view: Retained<Self> =
            unsafe { msg_send![super(this), initWithFrame: NSRect::from(frame)] };
        view.setWantsLayer(true);
        view
    }

    /// Calls `handler` at the end of every layout pass, replacing any handler
    /// set before. This is where subviews are given their frames.
    pub fn set_layout_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().layout.replace(Some(Rc::new(handler)));
    }

    /// The capturable surface a mounted leaf stored on this view, if any.
    #[must_use]
    pub fn capturable(&self) -> Option<Rc<dyn crate::capture::CapturableSurface>> {
        self.ivars().capturable.get()
    }

    /// The view's capturable slot — install once, clear on unmount.
    pub fn capturable_slot(&self) -> &crate::capture::CapturableSlot {
        &self.ivars().capturable
    }

    /// Calls `handler` with the new size every time the view's size changes,
    /// replacing any handler set before.
    pub fn set_resize_handler(&self, handler: impl Fn(&Self, Size) + 'static) {
        self.ivars().resize.replace(Some(Rc::new(handler)));
    }

    /// Lets `handler` decide which view receives a mouse event at a point,
    /// replacing any handler set before.
    ///
    /// The point is in the coordinates of the host view's superview, as
    /// `AppKit` hit testing is.
    pub fn set_hit_test_handler(&self, handler: impl Fn(&Self, Point) -> HitTest + 'static) {
        self.ivars().hit_test.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` when the view's backing store properties change —
    /// typically a move to a differently scaled display.
    pub fn set_backing_changed_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().backing_changed.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` every time the view moves into or out of a window —
    /// `viewDidMoveToWindow`, the point where a focus request becomes
    /// possible or is lost.
    pub fn set_window_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().window.replace(Some(Rc::new(handler)));
    }

    /// The visibility event this view fires — see
    /// [`VisibilityEmitter`](crate::visibility::VisibilityEmitter).
    pub fn visibility_emitter(&self) -> &VisibilityEmitter {
        &self.ivars().emitter
    }

    /// Calls `handler` every time the view moves into or out of a superview —
    /// `viewDidMoveToSuperview`, the point where an enclosing scroll surface
    /// may have changed.
    pub fn set_superview_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().superview.replace(Some(Rc::new(handler)));
    }

    /// Sends `event` to the pointer handler when it wants it; returns
    /// whether it consumed it.
    fn deliver_pointer(&self, event: PointerEvent, _native: &NSEvent) -> bool {
        if !self.ivars().pointer_events.get().wants(event) {
            return false;
        }
        let handler = self.ivars().pointer.borrow().clone();
        handler.is_some_and(|handler| handler(self, event))
    }

    /// Calls `handler` for each pointer `event` in `events`, replacing any
    /// handler set before.
    ///
    /// A tracking area covering the view's visible rect serves the events;
    /// [`PointerEvent::Moved`]'s point is in the view's own coordinates.
    /// The handler's return value is only meaningful for
    /// [`PointerEvent::CursorUpdate`]: `true` stops the event there,
    /// `false` lets `AppKit` continue to the next responder.
    pub fn set_pointer_handler(
        &self,
        events: PointerEvents,
        handler: impl Fn(&Self, PointerEvent) -> bool + 'static,
    ) {
        self.ivars().pointer.replace(Some(Rc::new(handler)));
        self.ivars().pointer_events.set(events);
        self.updateTrackingAreas();
    }

    /// Whether the pointer is currently over this view.
    #[must_use]
    pub fn is_pointer_inside(&self) -> bool {
        self.ivars().pointer_inside.get()
    }

    /// Lets `handler` decide whether a key press on this view is consumed,
    /// replacing any handler set before. A consumed `keyDown` goes no
    /// further; an unconsumed one is passed up the responder chain.
    pub fn set_key_handler(&self, handler: impl Fn(&Self, &KeyEvent) -> bool + 'static) {
        self.ivars().key.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` on a secondary click (`rightMouseDown`), replacing
    /// any handler set before.
    pub fn set_right_mouse_handler(&self, handler: impl Fn(&Self, &NSEvent) + 'static) {
        self.ivars().right_mouse.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` on `accessibilityPerformPress` — an assistive
    /// client's press on this element — and reports its answer as whether
    /// the press was handled, replacing any handler set before.
    ///
    /// Installing one is what makes the view operable: `AppKit` lists
    /// `AXPress` in the element's actions for a class that overrides
    /// `accessibilityPerformPress`, so the override alone puts the action
    /// on the element and this handler decides what it does.
    pub fn set_accessibility_press_handler(&self, handler: impl Fn(&Self) -> bool + 'static) {
        self.ivars()
            .accessibility_press
            .replace(Some(Rc::new(handler)));
    }

    /// Installs `accessibilityPerformIncrement` and
    /// `accessibilityPerformDecrement` handlers for `.a11y_adjustable(...)`.
    pub fn set_accessibility_adjustable_handlers(
        &self,
        increment: impl Fn(&Self) -> bool + 'static,
        decrement: impl Fn(&Self) -> bool + 'static,
    ) {
        let ivars = self.ivars();
        ivars
            .accessibility_increment
            .replace(Some(Rc::new(increment)));
        ivars
            .accessibility_decrement
            .replace(Some(Rc::new(decrement)));
    }

    /// Forwards unset `accessibilityLabel`, `accessibilityValue`,
    /// `accessibilityHelp` and `accessibilityCustomActions` queries to the
    /// installed primary content view.
    pub fn set_delegates_accessibility_to_primary(&self, delegates: bool) {
        self.ivars()
            .delegates_accessibility_to_primary
            .set(delegates);
    }

    fn primary_accessibility_target(&self) -> Option<Retained<NSView>> {
        let handler = self.ivars().primary_content.borrow().clone();
        handler.and_then(|handler| handler(self))
    }

    /// Lets `handler` answer the view's intrinsic measurements,
    /// `fittingSize` and `intrinsicContentSize`, for a layout container.
    pub fn set_measure_handler(&self, handler: impl Fn(&Self, MeasureProposal) -> Size + 'static) {
        self.ivars().measure.replace(Some(Rc::new(handler)));
    }

    /// Drops the installed measure handler, after which measurements fall
    /// back to `NSView`'s own intrinsic size.
    pub fn clear_measure_handler(&self) {
        self.ivars().measure.replace(None);
    }

    /// Drops every installed handler — the release boundary of the
    /// view's owner.
    ///
    /// Each `set_*_handler` slot answers `None` afterwards, so a callback
    /// `AppKit` delivers to this view does nothing by construction rather
    /// than reaching state the owner released, and the handlers no longer
    /// keep that state alive: layout, resize, hit-test, backing-changed,
    /// window, superview, measure, primary content, scroll surface,
    /// hidden, mouse, drop, pointer, key, right-mouse, accessibility-press
    /// and the response geometry's. The pointer
    /// tracking area is removed as well, since it exists only to serve the
    /// pointer handler.
    pub fn clear_handlers(&self) {
        let ivars = self.ivars();
        ivars.layout.replace(None);
        ivars.resize.replace(None);
        ivars.hit_test.replace(None);
        ivars.window.replace(None);
        ivars.superview.replace(None);
        ivars.measure.replace(None);
        ivars.primary_content.replace(None);
        ivars.scroll_surface_candidates.replace(None);
        ivars.hidden.replace(None);
        ivars.mouse_down.replace(None);
        ivars.mouse_dragged.replace(None);
        self.set_drop_handlers(&[], None);
        ivars.pointer.replace(None);
        ivars.pointer_events.set(PointerEvents::NONE);
        ivars.pointer_inside.set(false);
        self.updateTrackingAreas();
        ivars.key.replace(None);
        ivars.right_mouse.replace(None);
        ivars.accessibility_press.replace(None);
        ivars.accessibility_increment.replace(None);
        ivars.accessibility_decrement.replace(None);
        ivars.backing_changed.replace(None);
        ivars.geometry.clear();
    }

    /// One-way: from now on this view and its subtree are a ghost —
    /// pure visuals the transition host keeps on screen after semantics
    /// end. Survives `clear_handlers`: the mark is an ivar, not a handler
    /// slot. A retired host's `hitTest:` answers nil before consulting the
    /// handler, `accessibilityChildren` answers empty, and
    /// `isAccessibilityElement` / `acceptsFirstResponder` answer `NO`.
    pub fn retire(&self) {
        self.ivars().retired.set(true);
    }

    /// Whether [`retire`](HostView::retire) ran — the mark descendants
    /// test to know their visual ownership already transferred.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.ivars().retired.get()
    }

    /// Hides or unhides this host and its descendant views from `AppKit`
    /// accessibility without altering `retired`.
    pub fn set_accessibility_hidden(&self, hidden: bool) {
        self.ivars().accessibility_hidden.set(hidden);
    }

    /// Whether this host explicitly hides its accessibility subtree.
    #[must_use]
    pub fn is_accessibility_hidden(&self) -> bool {
        self.ivars().accessibility_hidden.get()
    }

    /// Whether the intrinsic content size reports the height the current
    /// Auto Layout width produces.
    ///
    /// When enabled and the view is parented under Auto Layout
    /// (`translatesAutoresizingMaskIntoConstraints` is off),
    /// `intrinsicContentSize` re-measures at the bounds width so wrapped
    /// content can grow vertically, and a width change during layout
    /// invalidates the intrinsic size so the constraint system re-queries.
    pub fn set_intrinsic_auto_layout(&self, enabled: bool) {
        self.ivars().intrinsic_auto_layout.set(enabled);
    }

    /// Whether the view manages its own safe area — the answer
    /// `wuiHandlesSafeArea` in the sibling backend reads, through the
    /// `cocoaUiManagesSafeArea` selector.
    pub fn set_manages_safe_area(&self, manages: bool) {
        self.ivars().manages_safe_area.set(manages);
    }

    /// Whether this view is a fill — the color, gradient and material
    /// leaves mark themselves through `cocoaUiIsFill`, and the wrappers the
    /// sibling backend considers transparent propagate the answer.
    pub fn set_is_fill(&self, fill: bool) {
        self.ivars().is_fill.set(fill);
    }

    /// Whether this view answers `cocoaUiIsFill` — reads the ivar directly
    /// for a caller holding the typed view.
    #[must_use]
    pub fn is_fill(&self) -> bool {
        self.ivars().is_fill.get()
    }

    /// Which `BackgroundLayout` slot this host renders — the child index
    /// that owns the background fill, `None` on an ordinary container.
    pub fn set_background_slot(&self, slot: Option<usize>) {
        self.ivars().background_slot.set(slot);
    }

    /// The `BackgroundLayout` slot marked at mount, if any.
    #[must_use]
    pub fn background_slot(&self) -> Option<usize> {
        self.ivars().background_slot.get()
    }

    /// The primary content the sibling backend's wrappers descend to — the
    /// answer `cocoaUiPrimaryContent` reports, and the link a scroll-surface
    /// or safe-area query follows into the view.
    pub fn set_primary_content_handler(
        &self,
        handler: impl Fn(&Self) -> Option<Retained<NSView>> + 'static,
    ) {
        self.ivars().primary_content.replace(Some(Rc::new(handler)));
    }

    /// The children that may be the scroll surface surrounding bars follow —
    /// the answer `cocoaUiScrollSurfaceCandidates` reports.
    pub fn set_scroll_surface_handler(
        &self,
        handler: impl Fn(&Self) -> Vec<Retained<NSView>> + 'static,
    ) {
        self.ivars()
            .scroll_surface_candidates
            .replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` when the view's `isHidden` flag changes — how a tab
    /// container tells a navigation stack inside the hidden page to release
    /// the window toolbar, `setNavigationChromeActive(_:)`'s equivalent.
    pub fn set_hidden_handler(&self, handler: impl Fn(&Self, bool) + 'static) {
        self.ivars().hidden.replace(Some(Rc::new(handler)));
    }

    /// Whether a hidden handler is registered — a container walking a pane's
    /// subtree flips only the views that asked for the notification.
    #[must_use]
    pub fn wants_hidden_events(&self) -> bool {
        self.ivars().hidden.borrow().is_some()
    }

    /// Calls `handler` on `mouseDown`, replacing any handler set before.
    /// Without a handler the event goes to `NSView`'s implementation.
    pub fn set_mouse_down_handler(&self, handler: impl Fn(&Self, &NSEvent) + 'static) {
        self.ivars().mouse_down.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` on `mouseDragged`, replacing any handler set before.
    /// Without a handler the event goes to `NSView`'s implementation.
    pub fn set_mouse_dragged_handler(&self, handler: impl Fn(&Self, &NSEvent) + 'static) {
        self.ivars().mouse_dragged.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` on `mouseUp`, replacing any handler set before.
    /// Without a handler the event goes to `NSView`'s implementation.
    pub fn set_mouse_up_handler(&self, handler: impl Fn(&Self, &NSEvent) + 'static) {
        self.ivars().mouse_up.replace(Some(Rc::new(handler)));
    }

    /// Makes the view a drop destination reporting to `handlers`, replacing
    /// any handlers set before.
    ///
    /// `types` are the pasteboard types the view registers for; an empty
    /// slice unregisters the view as a destination.
    pub fn set_drop_handlers(
        &self,
        types: &[&objc2_foundation::NSString],
        handlers: Option<DropHandlers>,
    ) {
        if let Some(handlers) = handlers {
            self.ivars().drop.replace(Some(Rc::new(handlers)));
            self.registerForDraggedTypes(&NSArray::from_slice(types));
        } else {
            self.ivars().drop.take();
            self.unregisterDraggedTypes();
        }
    }

    /// Adds `view` above the existing subviews.
    pub fn add_subview(&self, view: &NSView) {
        self.addSubview(view);
    }

    /// Removes `view`, one of this view's subviews.
    ///
    /// A `view` that is not a subview of this view breaks the contract: it is
    /// reported and the view is left where it is.
    pub fn remove_subview(&self, view: &NSView) {
        let this: &NSView = self;
        // SAFETY: a main-thread read of the view's superview, which the view
        // hierarchy keeps alive while `view` is in it.
        let parent = unsafe { view.superview() };
        if !parent.is_some_and(|parent| ptr::eq(&raw const *parent, this)) {
            contract_violation!("{view:?} is not a subview of {this:?}; the view is not removed");
            return;
        }
        view.removeFromSuperview();
    }

    /// Moves and resizes the view to `frame`, in its superview's coordinates.
    pub fn set_frame(&self, frame: Rect) {
        self.setFrame(frame.into());
    }

    /// Marks the view as needing a layout pass before it is next drawn.
    pub fn set_needs_layout(&self) {
        self.setNeedsLayout(true);
    }

    /// Runs any pending layout pass of this view and its subviews now.
    pub fn layout_if_needed(&self) {
        self.layoutSubtreeIfNeeded();
    }

    /// Device pixels per point where the view is drawn: its window's backing
    /// scale, or the main screen's before it is in a window.
    ///
    /// `None` when the view is in no window and the system has no screen.
    #[must_use]
    pub fn display_scale(&self) -> Option<f64> {
        self.window().map_or_else(
            || NSScreen::mainScreen(self.mtm()).map(|screen| screen.backingScaleFactor()),
            |window| Some(window.backingScaleFactor()),
        )
    }

    /// When intrinsic size is tracked under Auto Layout, records the
    /// current width and invalidates it when the width changed.
    fn track_intrinsic_width(&self) {
        let ivars = self.ivars();
        if !ivars.intrinsic_auto_layout.get()
            || ivars.measure.borrow().is_none()
            || self.translatesAutoresizingMaskIntoConstraints()
        {
            return;
        }
        let width = self.bounds().size.width;
        if width > 0.0 {
            let previous = ivars.last_auto_layout_width.replace(width);
            if (previous - width).abs() > 0.0 {
                self.invalidateIntrinsicContentSize();
            }
        }
    }

    /// Derives `accessibilityTitle` from visible descendant labels and
    /// accessible elements whenever no explicit title was set on this host.
    pub(crate) fn set_combines_accessibility_title(&self, combines: bool) {
        self.ivars().combines_accessibility_title.set(combines);
    }

    /// Merges descendants' labels in reading order and re-publishes their
    /// press actions on this host while hiding the merged descendants from
    /// `accessibilityChildren` (`AccessibilityChildren::Combine`,
    /// water-rs/waterui#4385).
    pub fn set_combines_accessibility_children(&self, combines: bool) {
        self.ivars().combines_accessibility_children.set(combines);
    }

    /// Excludes descendant and custom child accessibility elements from
    /// `accessibilityChildren` (`AccessibilityChildren::ExcludeDescendants`).
    pub(crate) fn set_excludes_accessibility_children(&self, excludes: bool) {
        self.ivars().excludes_accessibility_children.set(excludes);
    }

    /// Whether this host currently exposes custom child accessibility elements.
    #[must_use]
    pub fn has_custom_accessibility_children(&self) -> bool {
        !self
            .ivars()
            .custom_accessibility_children
            .borrow()
            .is_empty()
    }

    /// Updates the custom logical child accessibility elements published by
    /// this host (such as marks inside a canvas).
    ///
    /// Existing elements whose `id` remains present are updated in place so
    /// assistive focus is preserved across data and layout changes. Passing an
    /// empty slice restores default single-view behavior.
    pub fn set_custom_accessibility_children(&self, children: &[ChildElement]) {
        let mut by_id = self
            .ivars()
            .custom_accessibility_children_by_id
            .borrow_mut();
        let mut next_by_id = HashMap::with_capacity(children.len());
        let mut next_ordered = Vec::with_capacity(children.len());

        for spec in children {
            if spec.hidden {
                continue;
            }
            let element = by_id
                .remove(&spec.id)
                .unwrap_or_else(|| AccessibleChildElement::new(self));
            element.apply(spec);
            next_by_id.insert(spec.id, element.clone());
            next_ordered.push(element);
        }
        *by_id = next_by_id;
        drop(by_id);

        let has_children = !next_ordered.is_empty();
        *self.ivars().custom_accessibility_children.borrow_mut() = next_ordered;

        let this_view: &NSView = self;
        let accessibility = ProtocolObject::<dyn NSAccessibility>::from_ref(this_view);
        if has_children {
            accessibility.setAccessibilityElement(true);
            // SAFETY: reading immutable `NSAccessibilityRole` constants exported by AppKit.
            let is_unset = accessibility
                .accessibilityRole()
                .is_none_or(|role| &*role == unsafe { NSAccessibilityUnknownRole });
            if is_unset {
                // SAFETY: reading an immutable `NSAccessibilityRole` constant exported by AppKit.
                accessibility.setAccessibilityRole(Some(unsafe { NSAccessibilityGroupRole }));
                self.ivars().assigned_default_group_role.set(true);
            }
        } else if self.ivars().assigned_default_group_role.replace(false) {
            accessibility.setAccessibilityRole(None);
        }
    }

    fn has_accessibility_press_action(&self) -> bool {
        self.ivars().accessibility_press.borrow().is_some()
            || (self.ivars().combines_accessibility_children.get()
                && self.single_pressable_descendant().is_some())
    }

    /// The accessible descendant views this host flattens when combining
    /// children, in reading order: hidden, retired, and accessibility-hidden
    /// subtrees are skipped, `Label` leaves and accessibility elements are
    /// collected, and transparent container views are descended into.
    fn accessible_descendants(&self) -> Vec<Retained<NSView>> {
        fn collect(view: &NSView, out: &mut Vec<Retained<NSView>>) {
            for subview in &view.subviews() {
                if subview.isHidden() {
                    continue;
                }
                if let Some(host) = subview.downcast_ref::<HostView>()
                    && (host.ivars().retired.get() || host.ivars().accessibility_hidden.get())
                {
                    continue;
                }
                if subview.downcast_ref::<super::Label>().is_some() {
                    out.push(subview);
                    continue;
                }
                let element = ProtocolObject::<dyn NSAccessibility>::from_ref(&*subview);
                let empty_children = element
                    .accessibilityChildren()
                    .is_some_and(|children| children.is_empty());
                if element.isAccessibilityElement() {
                    let is_host_group = subview.downcast_ref::<HostView>().is_some_and(|host| {
                        !host.ivars().combines_accessibility_children.get() && !empty_children
                    });
                    if is_host_group {
                        if HostView::descendant_label(&subview).is_some()
                            || HostView::is_pressable_descendant(&subview)
                        {
                            out.push(subview.clone());
                        }
                        collect(&subview, out);
                    } else {
                        out.push(subview);
                    }
                    continue;
                }
                collect(&subview, out);
            }
        }
        let mut elements = Vec::new();
        collect(self, &mut elements);
        elements
    }

    fn descendant_label(subview: &NSView) -> Option<String> {
        let element = ProtocolObject::<dyn NSAccessibility>::from_ref(subview);
        if let Some(label) = element
            .accessibilityLabel()
            .filter(|value| !value.is_empty())
        {
            return Some(label.to_string());
        }
        if let Some(label) = subview.downcast_ref::<super::Label>() {
            return label
                .stripped_text()
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string());
        }
        element
            .accessibilityTitle()
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string())
    }

    fn is_pressable_descendant(subview: &NSView) -> bool {
        if let Some(button) = subview.downcast_ref::<NSButton>() {
            return button.isEnabled();
        }
        let element = ProtocolObject::<dyn NSAccessibility>::from_ref(subview);
        if !element.isAccessibilityEnabled() {
            return false;
        }
        if let Some(host) = subview.downcast_ref::<Self>() {
            return host.has_accessibility_press_action();
        }
        if subview.downcast_ref::<super::Label>().is_some() {
            return false;
        }
        // SAFETY: `isAccessibilitySelectorAllowed:` takes a selector and
        // returns `BOOL`.
        unsafe {
            msg_send![subview, isAccessibilitySelectorAllowed: sel!(accessibilityPerformPress)]
        }
    }

    fn perform_descendant_press(target: &NSView) -> bool {
        if let Some(button) = target.downcast_ref::<NSButton>() {
            if !button.isEnabled() {
                return false;
            }
            // SAFETY: `performClick:` invokes the button's target-action on the
            // main thread.
            unsafe { NSControl::performClick(button, None) };
            return true;
        }
        // SAFETY: `target` answered `true` to
        // `isAccessibilitySelectorAllowed:accessibilityPerformPress`.
        unsafe { msg_send![target, accessibilityPerformPress] }
    }

    fn single_pressable_descendant(&self) -> Option<Retained<NSView>> {
        let mut found: Option<Retained<NSView>> = None;
        for element in self.accessible_descendants() {
            if Self::is_pressable_descendant(&element) {
                if found.is_some() {
                    return None;
                }
                found = Some(element);
            }
        }
        found
    }

    fn combined_accessibility_label(&self) -> Option<Retained<NSString>> {
        let labels: Vec<String> = self
            .accessible_descendants()
            .iter()
            .filter_map(|element| Self::descendant_label(element))
            .collect();
        (!labels.is_empty()).then(|| NSString::from_str(&labels.join(", ")))
    }

    fn merged_accessibility_custom_actions(
        &self,
        inherited: Option<&NSArray<NSAccessibilityCustomAction>>,
    ) -> Retained<NSArray<NSAccessibilityCustomAction>> {
        let mut actions: Vec<Retained<NSAccessibilityCustomAction>> = Vec::new();
        for subview in self.accessible_descendants() {
            if Self::is_pressable_descendant(&subview)
                && let Some(name) = Self::descendant_label(&subview)
            {
                let target = subview.clone();
                let block = RcBlock::new(move || -> Bool {
                    Bool::new(Self::perform_descendant_press(&target))
                });
                actions.push(NSAccessibilityCustomAction::initWithName_handler(
                    NSAccessibilityCustomAction::alloc(),
                    &NSString::from_str(&name),
                    Some(&*block),
                ));
            }
            let element = ProtocolObject::<dyn NSAccessibility>::from_ref(&*subview);
            if let Some(own) = element.accessibilityCustomActions() {
                actions.extend(own.to_vec());
            }
        }
        if let Some(inherited) = inherited {
            actions.extend(inherited.to_vec());
        }
        NSArray::from_retained_slice(&actions)
    }

    fn combined_accessibility_title(&self) -> Option<Retained<NSString>> {
        fn collect(view: &NSView, out: &mut Vec<String>) {
            for subview in &view.subviews() {
                if subview.isHidden() {
                    continue;
                }
                if let Some(label) = subview.downcast_ref::<super::Label>() {
                    if let Some(text) = label.stripped_text() {
                        let text = text.to_string();
                        if !text.is_empty() {
                            out.push(text);
                        }
                    }
                    continue;
                }
                let element = ProtocolObject::<dyn NSAccessibility>::from_ref(&*subview);
                if element.isAccessibilityElement() {
                    let text = element
                        .accessibilityLabel()
                        .or_else(|| element.accessibilityTitle())
                        .map_or_default(|value| value.to_string());
                    if !text.is_empty() {
                        out.push(text);
                        continue;
                    }
                }
                collect(&subview, out);
            }
        }
        let mut parts = Vec::new();
        collect(self, &mut parts);
        (!parts.is_empty()).then(|| NSString::from_str(&parts.join(" ")))
    }

    /// The distances from each edge within which content is obscured by the
    /// window's title bar or toolbar.
    #[must_use]
    pub fn safe_area_insets(&self) -> EdgeInsets {
        let NSEdgeInsets {
            top,
            left,
            bottom,
            right,
        } = self.safeAreaInsets();
        EdgeInsets::new(top, left, bottom, right)
    }
}

struct AccessibleChildElementIvars {
    parent: Weak<HostView>,
    local_frame: Cell<Rect>,
    disabled: Cell<bool>,
    activate: RefCell<Option<Rc<dyn Fn()>>>,
}

define_class!(
    // SAFETY: `NSAccessibilityElement`'s designated initializer is `init`,
    // which `AccessibleChildElement::new` calls, and the class does not
    // implement `Drop`.
    #[unsafe(super(NSAccessibilityElement))]
    #[name = "CocoaUiAccessibleChildElement"]
    #[ivars = AccessibleChildElementIvars]
    struct AccessibleChildElement;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSAccessibilityElement`
    // subclass.
    unsafe impl NSObjectProtocol for AccessibleChildElement {}

    impl AccessibleChildElement {
        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame(&self) -> NSRect {
            guarded("AccessibleChildElement accessibilityFrame", || {
                let Some(parent) = self.ivars().parent.load() else {
                    return NSRect::ZERO;
                };
                NSAccessibilityFrameInView(&parent, self.ivars().local_frame.get().into())
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityFrameInParentSpace))]
        fn accessibility_frame_in_parent_space(&self) -> NSRect {
            guarded(
                "AccessibleChildElement accessibilityFrameInParentSpace",
                || self.ivars().local_frame.get().into(),
            )
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityPerformPress))]
        fn accessibility_perform_press(&self) -> bool {
            guarded("AccessibleChildElement accessibilityPerformPress", || {
                if self.ivars().disabled.get() {
                    return false;
                }
                let handler = self.ivars().activate.borrow().clone();
                handler.is_some_and(|handler| {
                    handler();
                    true
                })
            })
        }

        // SAFETY: see the module safety note. Advertise `AXPress` only when an
        // enabled activation callback is attached.
        #[unsafe(method(isAccessibilitySelectorAllowed:))]
        fn is_accessibility_selector_allowed(&self, selector: Sel) -> bool {
            guarded(
                "AccessibleChildElement isAccessibilitySelectorAllowed:",
                || {
                    if selector == sel!(accessibilityPerformPress) {
                        return !self.ivars().disabled.get()
                            && self.ivars().activate.borrow().is_some();
                    }
                    // SAFETY: see the module safety note.
                    unsafe { msg_send![super(self), isAccessibilitySelectorAllowed: selector] }
                },
            )
        }
    }
);

impl AccessibleChildElement {
    fn new(parent: &HostView) -> Retained<Self> {
        let mtm = MainThreadMarker::from(parent);
        let this = mtm.alloc::<Self>().set_ivars(AccessibleChildElementIvars {
            parent: Weak::new(parent),
            local_frame: Cell::new(Rect::ZERO),
            disabled: Cell::new(false),
            activate: RefCell::new(None),
        });
        // SAFETY: `init` is `NSAccessibilityElement`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let element: &NSAccessibilityElement = &this;
        let accessibility = ProtocolObject::<dyn NSAccessibility>::from_ref(element);
        accessibility.setAccessibilityElement(true);
        // SAFETY: `parent` is a live `HostView` (`NSView`), which is a valid
        // accessibility parent object.
        unsafe {
            accessibility.setAccessibilityParent(Some(AsRef::<AnyObject>::as_ref(parent)));
        }
        this
    }

    fn apply(&self, spec: &ChildElement) {
        self.ivars().local_frame.set(spec.frame);
        self.ivars().disabled.set(spec.disabled);
        self.ivars().activate.replace(spec.activate.clone());

        let element: &NSAccessibilityElement = self;
        let accessibility = ProtocolObject::<dyn NSAccessibility>::from_ref(element);
        accessibility.setAccessibilitySubrole(None);
        crate::accessibility::set_role(accessibility, spec.role);
        let label = spec.label.as_deref().map(NSString::from_str);
        accessibility.setAccessibilityLabel(label.as_deref());

        let role_owns_value =
            matches!(spec.role, crate::accessibility::Role::Heading(level) if level > 0);
        if spec.checked.is_none() && !role_owns_value {
            let value = spec.value.as_deref().map(NSString::from_str);
            // SAFETY: `NSString` is a valid property-list value for `accessibilityValue`.
            unsafe {
                accessibility
                    .setAccessibilityValue(value.as_deref().map(AsRef::<AnyObject>::as_ref));
            }
            accessibility.setAccessibilityValueDescription(None);
        }

        crate::accessibility::apply_state(
            accessibility,
            spec.disabled,
            spec.selected,
            spec.checked,
            spec.expanded,
            spec.busy,
            spec.invalid.as_deref(),
            None,
            true,
        );
    }
}

impl fmt::Debug for AccessibleChildElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessibleChildElement")
            .field("local_frame", &self.ivars().local_frame.get())
            .field("disabled", &self.ivars().disabled.get())
            .finish_non_exhaustive()
    }
}
