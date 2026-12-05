//! The view that hosts content laid out by Rust.
//!
//! # Safety
//!
//! The `unsafe` here defines a `UIView` subclass, forwards to `UIView`'s own
//! implementation of each method it overrides, and reads the view's trait
//! collection. Every override has the signature `UIView` declares, and
//! `UIKit` calls them, and trait collections are read, on the main thread.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::ptr;
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Bool, Sel};
use objc2::sel;
use objc2::{ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSMutableSet, NSObject, NSObjectProtocol, NSString};
use objc2_ui_kit::{
    NSObjectUIAccessibility, NSObjectUIAccessibilityAction,
    UIAccessibilityConvertFrameToScreenCoordinates, UIAccessibilityCustomAction,
    UIAccessibilityElement, UIAccessibilityLayoutChangedNotification,
    UIAccessibilityPostNotification, UIAccessibilityTraitButton, UIAccessibilityTraitLink,
    UIAccessibilityTraitNotEnabled, UIAccessibilityTraitSelected, UIButton, UICommand,
    UIControlEvents, UIEdgeInsets, UIEvent, UIGestureRecognizerState, UIHoverGestureRecognizer,
    UIKeyCommand, UIMenu, UIPress, UIPressesEvent, UITraitDisplayScale, UITraitEnvironment, UIView,
};

use super::key_commands::{KeyCommandRegistry, KeyCommands};
use super::trait_change::{TraitChangeObservation, register_trait_change};
use crate::accessibility::{Checked, ChildElement};
use crate::callback::guarded;
use crate::geometry::{EdgeInsets, Edges, MeasureProposal, Point, Rect, Size};
use crate::keys::{self, KeyEvent};
use waterui_contract::contract_violation;

use crate::pointer::{PointerEvent, PointerEvents};
use crate::response::{ReportsResponse, ResponseGeometry};
use crate::visibility::VisibilityEmitter;

/// What a [`HostView`]'s hit-test handler decides for a point.
#[derive(Debug, Clone)]
pub enum HitTest {
    /// Whatever `UIKit` would decide: the deepest subview under the point, or
    /// the host view itself.
    Default,
    /// Nothing here: the touch goes to whatever lies beneath the host view.
    Pass,
    /// Whatever `UIKit` would decide, except the host view itself: a
    /// container's own hits belong to whatever lies beneath it.
    PassIfSelf,
    /// This view receives the touch.
    View(Retained<UIView>),
}

type LayoutHandler = Rc<dyn Fn(&HostView)>;
type ResizeHandler = Rc<dyn Fn(&HostView, Size)>;
type HitTestHandler = Rc<dyn Fn(&HostView, Point) -> HitTest>;
type WindowHandler = Rc<dyn Fn(&HostView)>;
type MeasureHandler = Rc<dyn Fn(&HostView, MeasureProposal) -> Size>;
type PrimaryContentHandler = Rc<dyn Fn(&HostView) -> Option<Retained<UIView>>>;
type ScrollSurfaceHandler = Rc<dyn Fn(&HostView) -> Vec<Retained<UIView>>>;
type PointerHandler = Rc<dyn Fn(&HostView, PointerEvent) -> bool>;
type KeyHandler = Rc<dyn Fn(&HostView, &KeyEvent) -> bool>;
/// The handler `accessibilityActivate` calls; its answer is whether the
/// activation was handled.
type AccessibilityActivateHandler = Rc<dyn Fn(&HostView) -> bool>;
/// The handler `accessibilityIncrement` / `accessibilityDecrement` calls.
type AccessibilityAdjustHandler = Rc<dyn Fn(&HostView)>;

/// The handlers a [`HostView`] calls, and the state it keeps for them.
#[derive(Default)]
pub struct HostViewIvars {
    key_commands: RefCell<Option<Rc<KeyCommandRegistry>>>,
    menu_commands: RefCell<Vec<Retained<UIKeyCommand>>>,
    layout: RefCell<Option<LayoutHandler>>,
    resize: RefCell<Option<ResizeHandler>>,
    hit_test: RefCell<Option<HitTestHandler>>,
    window: RefCell<Option<WindowHandler>>,
    superview: RefCell<Option<WindowHandler>>,
    measure: RefCell<Option<MeasureHandler>>,
    primary_content: RefCell<Option<PrimaryContentHandler>>,
    scroll_surface_candidates: RefCell<Option<ScrollSurfaceHandler>>,
    /// Whether the view's own content is laid out against its bounds — the
    /// answer to "does this view manage its own safe area".
    manages_safe_area: Cell<bool>,
    /// The regions and edges this view erases from the safe-area insets its
    /// subtree sees — what `cocoaUiIgnoredSafeAreaEdges` reports: bits 0–3
    /// the container `Edges` mask, bits 4–7 the keyboard `Edges` mask, bit 8
    /// marking the view an ignore-safe-area wrapper so a reader can tell
    /// "ignores nothing" from "not an ignorer".
    ignored_safe_area_edges: Cell<u16>,
    /// Whether this view declares itself a fill — a view whose painted
    /// surface is a color, a gradient or a material — through
    /// `cocoaUiIsFill`.
    is_fill: Cell<bool>,
    /// Which `BackgroundLayout` child slot this fixed-container host was
    /// rendered as, when a `register_view` claim marked it; `None` for any
    /// other content.
    background_slot: Cell<Option<usize>>,
    /// Whether the Auto Layout width is tracked for intrinsic size; see
    /// [`set_intrinsic_auto_layout`](HostView::set_intrinsic_auto_layout).
    intrinsic_auto_layout: Cell<bool>,
    /// The width the intrinsic-content-size query was last invalidated for.
    last_auto_layout_width: Cell<f64>,
    /// The size the resize handler was last told about.
    reported_size: Cell<CGSize>,
    /// Whether this is a view controller's root view, which always fills its
    /// window; see [`window_root`].
    fills_window: Cell<bool>,
    pointer: RefCell<Option<PointerHandler>>,
    /// Which pointer events the pointer handler wants.
    pointer_events: Cell<PointerEvents>,
    /// Whether the pointer is currently over the view.
    pointer_inside: Cell<bool>,
    /// The one recognizer attached for the pointer handler, kept so the
    /// target stays alive and a replacement can detach it.
    hover_recognizer: RefCell<Option<Retained<UIHoverGestureRecognizer>>>,
    key: RefCell<Option<KeyHandler>>,
    /// `accessibilityActivate` — installed when the mounted content is
    /// operable through an assistive client's activate action.
    accessibility_activate: RefCell<Option<AccessibilityActivateHandler>>,
    /// `accessibilityIncrement` — installed by `.a11y_adjustable(...)`.
    accessibility_increment: RefCell<Option<AccessibilityAdjustHandler>>,
    /// `accessibilityDecrement` — installed by `.a11y_adjustable(...)`.
    accessibility_decrement: RefCell<Option<AccessibilityAdjustHandler>>,
    /// When set, unset `accessibilityValue` and `accessibilityHint` fall back
    /// to `primary_content`.
    delegates_accessibility_to_primary: Cell<bool>,
    /// The instance-owned visibility event: fires when this view's hidden,
    /// alpha, frame, bounds, window or superview state changes so
    /// subscribed descendants re-check presentation visibility.
    emitter: VisibilityEmitter,
    /// The capturable surface the mounted leaf stored on this view.
    capturable: crate::capture::CapturableSlot,
    /// The display-scale registration serving backing-scale subscribers.
    backing_changed: RefCell<Option<TraitChangeObservation>>,
    /// How the parent layout placed this view, and the response
    /// rectangle `accessibilityFrame` reports.
    geometry: ResponseGeometry,
    /// Whether the host merges its descendants' accessibility into itself —
    /// `SwiftUI` `.accessibilityElement(children: .combine)` semantics for the
    /// `Button` element a tappable host becomes (water-rs/waterui#2975).
    combines_accessibility_children: Cell<bool>,
    /// Whether `.a11y_children(ExcludeDescendants)` suppresses child
    /// accessibility elements on this host while keeping the host visible.
    excludes_accessibility_children: Cell<bool>,
    /// One-way ghost mark: a retired host and its subtree are pure visuals —
    /// outside hit testing, accessibility and focus. Not a handler slot, so
    /// `clear_handlers` cannot revoke it.
    retired: Cell<bool>,
    /// Logical child accessibility elements published by self-drawn content
    /// (such as a canvas), in `VoiceOver` navigation order.
    custom_accessibility_children: RefCell<Vec<Retained<AccessibleChildElement>>>,
    /// Stable child lookup by element id so updates reuse existing
    /// `UIAccessibilityElement` instances and preserve `VoiceOver` focus.
    custom_accessibility_children_by_id: RefCell<HashMap<u64, Retained<AccessibleChildElement>>>,
    /// Ordered ids of the currently exposed custom accessibility children,
    /// used to detect structural changes for layout-changed notifications.
    custom_accessibility_child_ids: RefCell<Vec<u64>>,
}

impl fmt::Debug for HostViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostViewIvars")
            .field("layout", &self.layout.borrow().is_some())
            .field("resize", &self.resize.borrow().is_some())
            .field("hit_test", &self.hit_test.borrow().is_some())
            .field("reported_size", &self.reported_size.get())
            .field("fills_window", &self.fills_window.get())
            .field("window", &self.window.borrow().is_some())
            .field("superview", &self.superview.borrow().is_some())
            .field("measure", &self.measure.borrow().is_some())
            .field("primary_content", &self.primary_content.borrow().is_some())
            .field(
                "scroll_surface_candidates",
                &self.scroll_surface_candidates.borrow().is_some(),
            )
            .field(
                "ignored_safe_area_edges",
                &self.ignored_safe_area_edges.get(),
            )
            .field("last_auto_layout_width", &self.last_auto_layout_width.get())
            .field("manages_safe_area", &self.manages_safe_area.get())
            .field("intrinsic_auto_layout", &self.intrinsic_auto_layout.get())
            .field("pointer", &self.pointer.borrow().is_some())
            .field("pointer_events", &self.pointer_events.get())
            .field("pointer_inside", &self.pointer_inside.get())
            .field(
                "hover_recognizer",
                &self.hover_recognizer.borrow().is_some(),
            )
            .field("key", &self.key.borrow().is_some())
            .field(
                "accessibility_activate",
                &self.accessibility_activate.borrow().is_some(),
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
            .field("backing_changed", &self.backing_changed.borrow().is_some())
            .field("geometry", &self.geometry)
            .field(
                "combines_accessibility_children",
                &self.combines_accessibility_children.get(),
            )
            .field(
                "excludes_accessibility_children",
                &self.excludes_accessibility_children.get(),
            )
            .finish_non_exhaustive()
    }
}

/// The closure a [`HoverTarget`] runs.
type HoverHandler = Rc<dyn Fn(&UIHoverGestureRecognizer)>;

/// The ivars of a [`HoverTarget`]: the closure it runs.
#[derive(Default)]
pub struct HoverTargetIvars {
    handler: RefCell<Option<HoverHandler>>,
}

impl fmt::Debug for HoverTargetIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HoverTargetIvars")
            .field("handler", &self.handler.borrow().is_some())
            .finish()
    }
}

define_class!(
    // SAFETY: `NSObject` asks a subclass to initialize through `init`, which
    // `HoverTarget::new` does, and the class does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "CocoaUiHoverTarget"]
    #[thread_kind = MainThreadOnly]
    #[ivars = HoverTargetIvars]
    #[derive(Debug)]
    /// The action target of a [`UIHoverGestureRecognizer`] attached to a
    /// [`HostView`]: the recognizer owns it, it forwards to the view's
    /// pointer handler.
    struct HoverTarget;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSObject` subclass.
    unsafe impl NSObjectProtocol for HoverTarget {}

    impl HoverTarget {
        // SAFETY: see the module safety note.
        #[unsafe(method(cocoaUiHover:))]
        fn cocoa_ui_hover(&self, recognizer: &UIHoverGestureRecognizer) {
            guarded("HoverTarget cocoaUiHover:", || {
                let handler = self.ivars().handler.borrow().clone();
                if let Some(handler) = handler {
                    handler(recognizer);
                }
            });
        }
    }
);

impl HoverTarget {
    /// A target that runs `handler` when its recognizer fires.
    fn new(mtm: MainThreadMarker, handler: HoverHandler) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(HoverTargetIvars {
            handler: RefCell::new(Some(handler)),
        });
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: `UIView` asks a subclass to initialize through its designated
    // initializer, which `HostView::new` does, and the class does not
    // implement `Drop`.
    #[unsafe(super(UIView))]
    #[name = "CocoaUiHostView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = HostViewIvars]
    #[derive(Debug)]
    /// A view whose layout, resizing and hit testing are Rust closures.
    ///
    /// Place subviews from the layout handler, which runs whenever `UIKit`
    /// lays the view out.
    pub struct HostView;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UIView` subclass.
    unsafe impl NSObjectProtocol for HostView {}

    impl HostView {
        // SAFETY: armed commands send this selector with themselves as sender.
        #[unsafe(method(cocoaUiContextMenuCommandFired:))]
        fn menu_command_fired(&self, command: &UICommand) {
            guarded("HostView cocoaUiContextMenuCommandFired:", || {
                let registry = self.ivars().key_commands.borrow().clone()
                    .expect("a context-menu command fired before its host armed commands");
                registry.fire(command);
            });
        }

        // SAFETY: UIResponder's declared signature, forwarding other selectors to super.
        #[unsafe(method(canPerformAction:withSender:))]
        fn can_perform_action_with_sender(&self, action: Sel, sender: Option<&AnyObject>) -> Bool {
            if action != sel!(cocoaUiContextMenuCommandFired:) {
                // SAFETY: the inherited responder query has this signature.
                return unsafe { msg_send![super(self), canPerformAction: action, withSender: sender] };
            }
            Bool::from(self.ivars().key_commands.borrow().as_ref().is_some_and(|registry| {
                sender.and_then(|sender| sender.downcast_ref::<UICommand>()).map_or_else(
                    || registry.any_armed(),
                    |command| registry.owns(command),
                )
            }))
        }

        // SAFETY: the responder property returns the menu's retained commands.
        #[unsafe(method_id(keyCommands))]
        fn key_commands_override(&self) -> Option<Retained<NSArray<UIKeyCommand>>> {
            guarded("HostView keyCommands", || {
                // SAFETY: `UIResponder.keyCommands`' declared signature.
                let inherited: Option<Retained<NSArray<UIKeyCommand>>> =
                    unsafe { msg_send![super(self), keyCommands] };
                match self.ivars().key_commands.borrow().as_ref() {
                    Some(registry) => registry.commands(
                        &self.ivars().menu_commands.borrow(),
                        inherited,
                        sel!(cocoaUiContextMenuCommandFired:),
                    ),
                    None => inherited,
                }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews_override(&self) {
            guarded("HostView layoutSubviews", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), layoutSubviews] };
                if self.ivars().fills_window.get()
                    && let Some(window) = self.window()
                {
                    self.setFrame(window.bounds());
                }
                self.ivars().geometry.commit(self);
                let handler = self.ivars().layout.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.track_intrinsic_width();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window_override(&self) {
            guarded("HostView didMoveToWindow", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), didMoveToWindow] };
                if let Some(window) = self.window() {
                    // The window's keyboard region exists from the first
                    // `WaterUI` view that reaches it; hosts read it and
                    // only mark.
                    let _ = crate::uikit::keyboard::region_for(&window);
                    // Re-entering a window whose regions moved while the
                    // host was out of the tree — a popped page — needs
                    // one pass to re-derive its children's placements.
                    if self.has_layout_handler() {
                        self.setNeedsLayout();
                    }
                }
                let handler = self.ivars().window.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(didMoveToSuperview))]
        fn did_move_to_superview_override(&self) {
            guarded("HostView didMoveToSuperview", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), didMoveToSuperview] };
                let handler = self.ivars().superview.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setHidden:))]
        fn set_hidden_override(&self, hidden: bool) {
            guarded("HostView setHidden:", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setHidden: hidden] };
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setAlpha:))]
        fn set_alpha_override(&self, alpha: f64) {
            guarded("HostView setAlpha:", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setAlpha: alpha] };
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(sizeThatFits:))]
        fn size_that_fits_override(&self, size: CGSize) -> CGSize {
            guarded("HostView sizeThatFits:", || {
                if let Some(handler) = self.ivars().measure.borrow().clone() {
                    return handler(self, MeasureProposal::fitted(size.into())).into();
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), sizeThatFits: size] }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size_override(&self) -> CGSize {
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
                        return CGSize::new(intrinsic.width, constrained.height);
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
        // selector for the sibling backend's safe-area erasure; it reads an
        // ivar and performs no layout. Bits 0–3 are the container `Edges`
        // mask, bits 4–7 the keyboard `Edges` mask, bit 8 marks the view an
        // ignore-safe-area wrapper.
        #[unsafe(method(cocoaUiIgnoredSafeAreaEdges))]
        fn ignored_safe_area_edges_override(&self) -> u16 {
            self.ivars().ignored_safe_area_edges.get()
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
        fn primary_content_override(&self) -> Option<Retained<UIView>> {
            let handler = self.ivars().primary_content.borrow().clone();
            handler.and_then(|handler| handler(self))
        }

        // SAFETY: see the module safety note. Exposed under a `cocoaUi`
        // selector for the sibling backend's scroll-surface search.
        #[unsafe(method_id(cocoaUiScrollSurfaceCandidates))]
        fn scroll_surface_candidates_override(&self) -> Retained<NSArray<UIView>> {
            let handler = self.ivars().scroll_surface_candidates.borrow().clone();
            NSArray::from_retained_slice(&handler.map_or_else(Vec::new, |handler| handler(self)))
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setFrame:))]
        fn set_frame_override(&self, frame: CGRect) {
            guarded("HostView setFrame:", || {
                let moved = self.frame().origin != frame.origin;
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setFrame: frame] };
                self.report_size();
                // A parent's layout pass translating the host — a banner
                // pushing a container down — gives the moved view no
                // layout pass, so the region readers in its subtree (the
                // host's own fill extension, every scroll surface) would
                // keep positions and insets derived for the old window
                // position; the move marks them the way a keyboard
                // notification does. A host under a scroll surface reads
                // no regions — `mark_region_readers` never descends one —
                // so marking there would only relayout the row.
                if moved && self.window().is_some() && !crate::view::inside_scroll_surface(self)
                {
                    crate::uikit::keyboard::mark_region_readers(self);
                }
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(setBounds:))]
        fn set_bounds_override(&self, bounds: CGRect) {
            guarded("HostView setBounds:", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setBounds: bounds] };
                self.report_size();
                self.ivars().emitter.emit();
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame_override(&self) -> CGRect {
            guarded("HostView accessibilityFrame", || {
                self.ivars()
                    .geometry
                    .accessibility_frame(self)
                    // SAFETY: see the module safety note.
                    .unwrap_or_else(|| unsafe { msg_send![super(self), accessibilityFrame] })
            })
        }

        // SAFETY: see the module safety note. `NSObject`'s
        // `UIAccessibility` implementation answers `NO`, so a host with no
        // handler claims no activation.
        #[unsafe(method(accessibilityActivate))]
        fn accessibility_activate_override(&self) -> bool {
            guarded("HostView accessibilityActivate", || {
                let handler = self.ivars().accessibility_activate.borrow().clone();
                if let Some(handler) = handler {
                    return handler(self);
                }
                if self.ivars().combines_accessibility_children.get()
                    && let Some(target) = self.single_activatable_descendant()
                {
                    return Self::activate_descendant(&target, self.mtm());
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), accessibilityActivate] }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityIncrement))]
        fn accessibility_increment_override(&self) {
            guarded("HostView accessibilityIncrement", || {
                let handler = self.ivars().accessibility_increment.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                    return;
                }
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), accessibilityIncrement] };
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityDecrement))]
        fn accessibility_decrement_override(&self) {
            guarded("HostView accessibilityDecrement", || {
                let handler = self.ivars().accessibility_decrement.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                    return;
                }
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), accessibilityDecrement] };
            });
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityValue))]
        fn accessibility_value_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityValue", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityValue] };
                if !self.ivars().delegates_accessibility_to_primary.get()
                    || inherited.as_ref().is_some_and(|value| !value.is_empty())
                {
                    return inherited;
                }
                self.primary_accessibility_target()
                    .and_then(|child| child.accessibilityValue(self.mtm()))
                    .or(inherited)
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityHint))]
        fn accessibility_hint_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityHint", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityHint] };
                if !self.ivars().delegates_accessibility_to_primary.get()
                    || inherited.as_ref().is_some_and(|hint| !hint.is_empty())
                {
                    return inherited;
                }
                self.primary_accessibility_target()
                    .and_then(|child| child.accessibilityHint(self.mtm()))
                    .or(inherited)
            })
        }

        // SAFETY: see the module safety note. A label written onto the
        // host — `accessibility_metadata`'s `a11y_label` stores it here —
        // wins; a combining host otherwise announces its descendants'
        // labels merged.
        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label_override(&self) -> Option<Retained<NSString>> {
            guarded("HostView accessibilityLabel", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSString>> =
                    unsafe { msg_send![super(self), accessibilityLabel] };
                if !self.ivars().combines_accessibility_children.get()
                    || inherited.as_ref().is_some_and(|label| !label.is_empty())
                {
                    return inherited;
                }
                self.combined_accessibility_label()
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityCustomActions))]
        fn accessibility_custom_actions_override(
            &self,
        ) -> Option<Retained<NSArray<UIAccessibilityCustomAction>>> {
            guarded("HostView accessibilityCustomActions", || {
                // SAFETY: see the module safety note.
                let inherited: Option<Retained<NSArray<UIAccessibilityCustomAction>>> =
                    unsafe { msg_send![super(self), accessibilityCustomActions] };
                if !self.ivars().combines_accessibility_children.get() {
                    return inherited;
                }
                Some(self.merged_accessibility_custom_actions(inherited.as_deref()))
            })
        }

        // SAFETY: see the module safety note. A UIKit accessibility container
        // cannot be both an accessibility element and a container of
        // `accessibilityElements`: when custom logical children are exposed
        // (and neither combined nor excluded), this view acts as a container.
        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element_override(&self) -> bool {
            guarded("HostView isAccessibilityElement", || {
                if self.ivars().retired.get() {
                    return false;
                }
                if !self.ivars().custom_accessibility_children.borrow().is_empty()
                    && !self.ivars().combines_accessibility_children.get()
                    && !self.ivars().excludes_accessibility_children.get()
                    && !self.accessibilityElementsHidden(self.mtm())
                {
                    return false;
                }
                // SAFETY: see the module safety note.
                unsafe { msg_send![super(self), isAccessibilityElement] }
            })
        }

        // SAFETY: see the module safety note. Exposes custom logical children
        // when present and not hidden, combined, or excluded.
        #[unsafe(method_id(accessibilityElements))]
        fn accessibility_elements_override(&self) -> Option<Retained<NSArray<AnyObject>>> {
            guarded("HostView accessibilityElements", || {
                if self.ivars().retired.get()
                    || self.ivars().combines_accessibility_children.get()
                    || self.ivars().excludes_accessibility_children.get()
                    || self.accessibilityElementsHidden(self.mtm())
                {
                    return None;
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
                unsafe { msg_send![super(self), accessibilityElements] }
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(hitTest:withEvent:))]
        fn hit_test_override(
            &self,
            point: CGPoint,
            event: Option<&UIEvent>,
        ) -> Option<Retained<UIView>> {
            guarded("HostView hitTest:withEvent:", || {
                let handler = self.ivars().hit_test.borrow().clone();
                match handler.map_or(HitTest::Default, |handler| handler(self, point.into())) {
                    HitTest::Default => self.default_hit_test(point, event),
                    HitTest::Pass => None,
                    HitTest::PassIfSelf => {
                        let this: &UIView = self;
                        self.default_hit_test(point, event)
                            .filter(|hit| !ptr::eq(&raw const **hit, this))
                    }
                    HitTest::View(view) => Some(view),
                }
            })
        }

        // SAFETY: see the module safety note. A retired host refuses first
        // responder — the ghost keeps no focus membership.
        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder_override(&self) -> Bool {
            if self.ivars().retired.get() {
                return Bool::NO;
            }
            // SAFETY: see the module safety note.
            unsafe { msg_send![super(self), canBecomeFirstResponder] }
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(pressesBegan:withEvent:))]
        fn presses_began_override(
            &self,
            presses: &objc2_foundation::NSSet<UIPress>,
            event: Option<&UIPressesEvent>,
        ) {
            guarded("HostView pressesBegan:withEvent:", || {
                let handler = self.ivars().key.borrow().clone();
                let unconsumed = NSMutableSet::<UIPress>::new();
                for press in presses {
                    let consumed = handler.as_ref().is_some_and(|handler| {
                        press
                            .key(self.mtm())
                            .is_some_and(|key| handler(self, &keys::key_event(&key)))
                    });
                    if !consumed {
                        unconsumed.addObject(&press);
                    }
                }
                // A key event where every press was consumed is fully
                // handled; only the leftover presses reach `super`.
                if unconsumed.count() != 0 {
                    // SAFETY: see the module safety note.
                    unsafe {
                        let _: () =
                            msg_send![super(self), pressesBegan: &*unconsumed, withEvent: event];
                    }
                }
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
    /// A scope routing context-menu commands through this host's own registry.
    #[must_use]
    pub fn menu_commands(&self) -> KeyCommands {
        let registry = self
            .ivars()
            .key_commands
            .borrow_mut()
            .get_or_insert_with(|| Rc::new(KeyCommandRegistry::default()))
            .clone();
        KeyCommands::in_registry_with_action(registry, sel!(cocoaUiContextMenuCommandFired:))
    }

    /// Replaces the menu commands this host vends to its responder chain.
    pub fn set_menu_commands(&self, menu: Option<&UIMenu>) {
        self.ivars()
            .menu_commands
            .replace(menu.map_or_else(Vec::new, super::menu::key_commands));
    }

    /// How many commands this host's menu has armed.
    #[cfg(feature = "native-test")]
    #[must_use]
    pub fn armed_command_count(&self) -> usize {
        self.ivars()
            .key_commands
            .borrow()
            .as_ref()
            .map_or(0, |registry| registry.armed())
    }

    /// A host view occupying `frame` in its future superview's coordinates.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, frame: Rect) -> Retained<Self> {
        Self::with_ivars(mtm, frame, HostViewIvars::default())
    }

    fn with_ivars(mtm: MainThreadMarker, frame: Rect, ivars: HostViewIvars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: `initWithFrame:` is `UIView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: CGRect::from(frame)] }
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

    /// Lets `handler` decide which view receives a touch at a point,
    /// replacing any handler set before.
    ///
    /// The point is in the host view's own coordinates, as `UIKit` hit
    /// testing is.
    pub fn set_hit_test_handler(&self, handler: impl Fn(&Self, Point) -> HitTest + 'static) {
        self.ivars().hit_test.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` every time the view moves into or out of a window —
    /// `didMoveToWindow`, the point where a focus request becomes possible
    /// or is lost.
    pub fn set_window_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().window.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` when the view's display scale changes — the
    /// `UITraitDisplayScale` trait, which a backing-scale change rides on.
    /// The handler decides whether the change matters to it. Replaces any
    /// handler set before.
    pub fn set_backing_changed_handler(&self, handler: impl Fn(&Self) + 'static) {
        let registration = register_trait_change::<UIView, _>(
            self,
            UITraitDisplayScale::class().as_ref(),
            handler,
        );
        self.ivars().backing_changed.replace(Some(registration));
    }

    /// Sends the hover recognizer's state change to the pointer handler
    /// when it wants that event.
    fn deliver_hover(&self, recognizer: &UIHoverGestureRecognizer) {
        let events = self.ivars().pointer_events.get();
        let handler = self.ivars().pointer.borrow().clone();
        let Some(handler) = handler else { return };
        match recognizer.state() {
            UIGestureRecognizerState::Began => {
                self.ivars().pointer_inside.set(true);
                if events.wants(PointerEvent::Entered) {
                    handler(self, PointerEvent::Entered);
                }
            }
            UIGestureRecognizerState::Changed => {
                if events.wants(PointerEvent::Moved(Point::ZERO)) {
                    let point = recognizer.locationInView(Some(self));
                    handler(self, PointerEvent::Moved(point.into()));
                }
            }
            UIGestureRecognizerState::Ended
            | UIGestureRecognizerState::Cancelled
            | UIGestureRecognizerState::Failed => {
                self.ivars().pointer_inside.set(false);
                if events.wants(PointerEvent::Exited) {
                    handler(self, PointerEvent::Exited);
                }
            }
            _ => {}
        }
    }

    /// Calls `handler` for each pointer `event` in `events`, replacing any
    /// handler set before.
    ///
    /// The events arrive through a `UIHoverGestureRecognizer`;
    /// [`PointerEvent::Moved`]'s point is in the view's own coordinates.
    /// `UIKit` has no cursor contract, so [`PointerEvent::CursorUpdate`] is
    /// never delivered and the handler's return value is ignored.
    pub fn set_pointer_handler(
        &self,
        events: PointerEvents,
        handler: impl Fn(&Self, PointerEvent) -> bool + 'static,
    ) {
        self.ivars().pointer.replace(Some(Rc::new(handler)));
        self.ivars().pointer_events.set(events);
        let mtm = self.mtm();
        let weak = Weak::new(self);
        let target = HoverTarget::new(
            mtm,
            Rc::new(move |recognizer: &UIHoverGestureRecognizer| {
                if let Some(view) = weak.load() {
                    view.deliver_hover(recognizer);
                }
            }),
        );
        // SAFETY: `target` owns the handler and `cocoaUiHover:` is its
        // declared action; the recognizer retains its target.
        let recognizer = unsafe {
            UIHoverGestureRecognizer::initWithTarget_action(
                UIHoverGestureRecognizer::alloc(mtm),
                Some(AsRef::<AnyObject>::as_ref(&*target)),
                Some(sel!(cocoaUiHover:)),
            )
        };
        self.addGestureRecognizer(&recognizer);
        if let Some(previous) = self.ivars().hover_recognizer.replace(Some(recognizer)) {
            self.removeGestureRecognizer(&previous);
        }
    }

    /// Whether the pointer is currently over this view.
    #[must_use]
    pub fn is_pointer_inside(&self) -> bool {
        self.ivars().pointer_inside.get()
    }

    /// Lets `handler` decide whether a key press on this view is consumed,
    /// replacing any handler set before. A press `handler` consumes is
    /// removed from the set `pressesBegan` forwards; the rest continue up
    /// the responder chain.
    pub fn set_key_handler(&self, handler: impl Fn(&Self, &KeyEvent) -> bool + 'static) {
        self.ivars().key.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` every time the view moves into or out of a superview —
    /// `didMoveToSuperview`, the point where an enclosing scroll surface may
    /// have changed.
    pub fn set_superview_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().superview.replace(Some(Rc::new(handler)));
    }

    /// Calls `handler` on `accessibilityActivate` — an assistive client's
    /// activation of this element, `VoiceOver`'s double-tap — and reports its
    /// answer as whether the activation was handled, replacing any handler
    /// set before.
    ///
    /// `UIKit` lists no activate action the way `AppKit` lists `AXPress` for
    /// an `accessibilityPerformPress` override — the activation gesture is
    /// always offered, so a host that is an element for another reason, such
    /// as a label set through accessibility metadata, keeps `NSObject`'s `NO`
    /// answer and advertises no activation it cannot perform.
    pub fn set_accessibility_activate_handler(&self, handler: impl Fn(&Self) -> bool + 'static) {
        self.ivars()
            .accessibility_activate
            .replace(Some(Rc::new(handler)));
    }

    /// Installs `accessibilityIncrement` and `accessibilityDecrement` handlers
    /// for `.a11y_adjustable(...)`.
    pub fn set_accessibility_adjustable_handlers(
        &self,
        increment: impl Fn(&Self) + 'static,
        decrement: impl Fn(&Self) + 'static,
    ) {
        let ivars = self.ivars();
        ivars
            .accessibility_increment
            .replace(Some(Rc::new(increment)));
        ivars
            .accessibility_decrement
            .replace(Some(Rc::new(decrement)));
    }

    /// Whether adjustable increment/decrement handlers are installed on this host.
    #[must_use]
    pub(crate) fn is_accessibility_adjustable(&self) -> bool {
        self.ivars().accessibility_increment.borrow().is_some()
            || self.ivars().accessibility_decrement.borrow().is_some()
    }

    /// Forwards unset `accessibilityValue` and `accessibilityHint` queries to
    /// the installed primary content view.
    pub fn set_delegates_accessibility_to_primary(&self, delegates: bool) {
        self.ivars()
            .delegates_accessibility_to_primary
            .set(delegates);
    }

    fn primary_accessibility_target(&self) -> Option<Retained<UIView>> {
        let handler = self.ivars().primary_content.borrow().clone();
        handler.and_then(|handler| handler(self))
    }

    /// The visibility event this view fires — see
    /// [`VisibilityEmitter`](crate::visibility::VisibilityEmitter).
    pub fn visibility_emitter(&self) -> &VisibilityEmitter {
        &self.ivars().emitter
    }

    /// Lets `handler` answer the view's intrinsic measurements,
    /// `sizeThatFits` and `intrinsicContentSize`, for a layout container.
    pub fn set_measure_handler(&self, handler: impl Fn(&Self, MeasureProposal) -> Size + 'static) {
        self.ivars().measure.replace(Some(Rc::new(handler)));
    }

    /// Drops the installed measure handler, after which measurements fall
    /// back to `UIView`'s own intrinsic size.
    pub fn clear_measure_handler(&self) {
        self.ivars().measure.replace(None);
    }

    /// Drops every installed handler — the release boundary of the
    /// view's owner.
    ///
    /// Each `set_*_handler` slot answers `None` afterwards, so a callback
    /// `UIKit` delivers to this view does nothing by construction rather
    /// than reaching state the owner released, and the handlers no longer
    /// keep that state alive: layout, resize, hit-test, backing-changed,
    /// window, superview, measure, primary content, scroll surface, pointer,
    /// key, accessibility-activate and the response geometry's. The hover
    /// recognizer is removed as
    /// well, since it exists only to serve the pointer handler.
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
        ivars.pointer.replace(None);
        ivars.pointer_events.set(PointerEvents::NONE);
        ivars.pointer_inside.set(false);
        if let Some(recognizer) = ivars.hover_recognizer.replace(None) {
            self.removeGestureRecognizer(&recognizer);
        }
        ivars.key.replace(None);
        ivars.accessibility_activate.replace(None);
        ivars.accessibility_increment.replace(None);
        ivars.accessibility_decrement.replace(None);
        ivars.menu_commands.borrow_mut().clear();
        ivars.backing_changed.replace(None);
        ivars.geometry.clear();
    }

    /// One-way: from now on this view and its subtree are a ghost —
    /// pure visuals the transition host keeps on screen after semantics
    /// end. Survives `clear_handlers`: the mark is an ivar, not a handler
    /// slot. Retiring disables interaction and hides the subtree from
    /// accessibility, and `canBecomeFirstResponder` answers `NO`.
    pub fn retire(&self) {
        self.ivars().retired.set(true);
        self.setUserInteractionEnabled(false);
        self.setAccessibilityElementsHidden(true, self.mtm());
    }

    /// Whether [`retire`](HostView::retire) ran — the mark descendants
    /// test to know their visual ownership already transferred.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.ivars().retired.get()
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
    /// leaves mark themselves through `cocoaUiIsFill`; the sibling backend
    /// reads the answer through the `cocoaUiPrimaryContent` chain, so a
    /// transparent wrapper stays a fill without the wrapper copying the
    /// bit.
    pub fn set_is_fill(&self, fill: bool) {
        self.ivars().is_fill.set(fill);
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

    /// The regions and edges this view erases from the safe-area insets
    /// its subtree sees — what an ignore-safe-area wrapper reports through
    /// the `cocoaUiIgnoredSafeAreaEdges` selector the sibling backend's
    /// region math consults on its ancestor walk: `container` on bits 0–3,
    /// `keyboard` on bits 4–7, bit 8 marking the view an ignorer so a
    /// wrapper that ignores nothing still answers as one.
    pub fn set_ignored_safe_area_edges(&self, container: Edges, keyboard: Edges) {
        self.ivars()
            .ignored_safe_area_edges
            .set(u16::from(container.mask()) | (u16::from(keyboard.mask()) << 4) | 0x100);
    }

    /// Whether this host runs a layout handler — what the window's
    /// keyboard notification walk marks so the pass re-places the host's
    /// children against the new region boundaries.
    pub(crate) fn has_layout_handler(&self) -> bool {
        self.ivars().layout.borrow().is_some()
    }

    /// The primary content the sibling backend's wrappers descend to — the
    /// answer `cocoaUiPrimaryContent` reports, and the link a scroll-surface
    /// or safe-area query follows into the view.
    pub fn set_primary_content_handler(
        &self,
        handler: impl Fn(&Self) -> Option<Retained<UIView>> + 'static,
    ) {
        self.ivars().primary_content.replace(Some(Rc::new(handler)));
    }

    /// The children that may be the scroll surface surrounding bars follow —
    /// the answer `cocoaUiScrollSurfaceCandidates` reports.
    pub fn set_scroll_surface_handler(
        &self,
        handler: impl Fn(&Self) -> Vec<Retained<UIView>> + 'static,
    ) {
        self.ivars()
            .scroll_surface_candidates
            .replace(Some(Rc::new(handler)));
    }

    /// Adds `view` above the existing subviews.
    pub fn add_subview(&self, view: &UIView) {
        self.addSubview(view);
    }

    /// Removes `view`, one of this view's subviews.
    ///
    /// A `view` that is not a subview of this view breaks the contract: it is
    /// reported and the view is left where it is.
    pub fn remove_subview(&self, view: &UIView) {
        let this: &UIView = self;
        if !view
            .superview()
            .is_some_and(|parent| ptr::eq(&raw const *parent, this))
        {
            contract_violation!("{view:?} is not a subview of {this:?}; the view is not removed");
            return;
        }
        view.removeFromSuperview();
    }

    /// Whether the host merges its descendants' accessibility into itself —
    /// `AccessibilityChildren::Combine` semantics for any role, as well as the
    /// `Button`-trait element a tappable host becomes
    /// (water-rs/waterui#2975, water-rs/waterui#4385).
    ///
    /// While set, an empty `accessibilityLabel` reads the descendants' labels
    /// joined in reading order, `accessibilityCustomActions` re-publishes the
    /// descendants' activatable elements, and when the host carries no
    /// `accessibilityActivate` handler of its own, activating forwards to a
    /// lone activatable descendant.
    ///
    /// Adjustable and text-input descendants cannot be merged — `UIKit`
    /// exposes no action that stands in for their interactions, so they
    /// keep needing elements of their own.
    pub fn set_combines_accessibility_children(&self, combines: bool) {
        self.ivars().combines_accessibility_children.set(combines);
    }

    /// Suppresses custom child accessibility elements on this host while
    /// preserving the host itself as an accessibility leaf.
    pub fn set_excludes_accessibility_children(&self, excludes: bool) {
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
    /// `VoiceOver` focus is preserved across data and layout changes. Passing an
    /// empty slice restores default single-view behavior.
    pub fn set_custom_accessibility_children(&self, children: &[ChildElement]) {
        let mut by_id = self
            .ivars()
            .custom_accessibility_children_by_id
            .borrow_mut();
        let mut next_by_id = HashMap::with_capacity(children.len());
        let mut next_ordered = Vec::with_capacity(children.len());
        let mut next_ids = Vec::with_capacity(children.len());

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
            next_ids.push(spec.id);
        }
        *by_id = next_by_id;
        drop(by_id);

        *self.ivars().custom_accessibility_children.borrow_mut() = next_ordered;
        let structure_changed = {
            let mut prev_ids = self.ivars().custom_accessibility_child_ids.borrow_mut();
            let changed = *prev_ids != next_ids;
            *prev_ids = next_ids;
            changed
        };
        if structure_changed {
            // SAFETY: `UIAccessibilityLayoutChangedNotification` is an
            // immutable UIKit notification constant; `None` lets VoiceOver keep
            // focus on the matching retained element.
            unsafe {
                UIAccessibilityPostNotification(UIAccessibilityLayoutChangedNotification, None);
            }
        }
    }

    /// The accessibility elements `view` flattens to for a combining
    /// host, in `VoiceOver` order: subviews are walked in order, hidden or
    /// `accessibilityElementsHidden` subtrees are skipped, an accessibility
    /// element is a leaf, and any other view is descended into.
    fn accessible_descendants(&self) -> Vec<Retained<UIView>> {
        fn collect(view: &UIView, mtm: MainThreadMarker, out: &mut Vec<Retained<UIView>>) {
            for subview in &view.subviews() {
                if subview.isHidden() || subview.accessibilityElementsHidden(mtm) {
                    continue;
                }
                // `UILabel` returns `isAccessibilityElement == false` before layout / outside a
                // window (`resolve::render`), so collect `Label` directly like AppKit does.
                if subview.downcast_ref::<super::Label>().is_some() {
                    out.push(subview);
                    continue;
                }
                if subview.isAccessibilityElement(mtm) {
                    out.push(subview);
                } else {
                    collect(&subview, mtm, out);
                }
            }
        }
        let mut elements = Vec::new();
        collect(self, self.mtm(), &mut elements);
        elements
    }

    /// Activates an enabled descendant control (`UIButton` fires
    /// `TouchUpInside`; custom elements run `accessibilityActivate`).
    fn activate_descendant(target: &UIView, mtm: MainThreadMarker) -> bool {
        if let Some(button) = target.downcast_ref::<UIButton>() {
            if !button.isEnabled() {
                return false;
            }
            button.sendActionsForControlEvents(UIControlEvents::TouchUpInside);
            return true;
        }
        target.accessibilityActivate(mtm)
    }

    /// The lone enabled activatable descendant, when there is exactly one.
    fn single_activatable_descendant(&self) -> Option<Retained<UIView>> {
        let mtm = self.mtm();
        // SAFETY: the trait constants are immutable `u64`s published by
        // `UIKit`.
        let (activatable, not_enabled) = unsafe {
            (
                UIAccessibilityTraitButton | UIAccessibilityTraitLink,
                UIAccessibilityTraitNotEnabled,
            )
        };
        let mut found: Option<Retained<UIView>> = None;
        for element in self.accessible_descendants() {
            let traits = element.accessibilityTraits(mtm);
            if traits & activatable != 0 && traits & not_enabled == 0 {
                if found.is_some() {
                    return None;
                }
                found = Some(element);
            }
        }
        found
    }

    /// The descendants' labels joined — what a combining host announces
    /// when it carries no label of its own.
    fn combined_accessibility_label(&self) -> Option<Retained<NSString>> {
        let mtm = self.mtm();
        let labels: Vec<String> = self
            .accessible_descendants()
            .iter()
            .filter_map(|element| element.accessibilityLabel(mtm))
            .filter(|label| !label.is_empty())
            .map(|label| label.to_string())
            .collect();
        (!labels.is_empty()).then(|| NSString::from_str(&labels.join(", ")))
    }

    /// The custom actions a combining host publishes: each descendant
    /// element carrying the `Button` or `Link` trait becomes a
    /// `UIAccessibilityCustomAction` named by its label that fires that
    /// element's `accessibilityActivate` — nested controls stay reachable
    /// through the `VoiceOver` actions rotor while the host reads as a
    /// leaf. A descendant's own custom actions pass through after it; the
    /// host's inherited ones come last.
    fn merged_accessibility_custom_actions(
        &self,
        inherited: Option<&NSArray<UIAccessibilityCustomAction>>,
    ) -> Retained<NSArray<UIAccessibilityCustomAction>> {
        let mtm = self.mtm();
        // SAFETY: the trait constants are immutable `u64`s published by
        // `UIKit`.
        let (activatable, not_enabled) = unsafe {
            (
                UIAccessibilityTraitButton | UIAccessibilityTraitLink,
                UIAccessibilityTraitNotEnabled,
            )
        };
        let mut actions: Vec<Retained<UIAccessibilityCustomAction>> = Vec::new();
        for element in self.accessible_descendants() {
            let traits = element.accessibilityTraits(mtm);
            if traits & activatable != 0
                && traits & not_enabled == 0
                && let Some(name) = element
                    .accessibilityLabel(mtm)
                    .filter(|label| !label.is_empty())
            {
                let element = element.clone();
                let block = RcBlock::new(
                    move |_action: ptr::NonNull<UIAccessibilityCustomAction>| -> Bool {
                        Bool::new(Self::activate_descendant(&element, mtm))
                    },
                );
                // SAFETY: the action copies the handler block, whose copy
                // owns the element for the action's life; `name` and the
                // block pointer are valid arguments.
                actions.push(unsafe {
                    UIAccessibilityCustomAction::initWithName_actionHandler(
                        UIAccessibilityCustomAction::alloc(mtm),
                        &name,
                        RcBlock::as_ptr(&block),
                    )
                });
            }
            if let Some(own) = element.accessibilityCustomActions(mtm) {
                actions.extend(own.to_vec());
            }
        }
        if let Some(inherited) = inherited {
            actions.extend(inherited.to_vec());
        }
        NSArray::from_retained_slice(&actions)
    }

    /// Moves the view to `frame`, in its superview's coordinates.
    pub fn set_frame(&self, frame: Rect) {
        self.setFrame(frame.into());
    }

    /// Marks the view as needing a layout pass before it is next drawn.
    pub fn set_needs_layout(&self) {
        self.setNeedsLayout();
    }

    /// Runs any pending layout pass of this view and its subviews now.
    pub fn layout_if_needed(&self) {
        self.layoutIfNeeded();
    }

    /// Device pixels per point where the view is drawn, from its trait
    /// collection.
    ///
    /// `None` while the view is outside any window scene, where the scale is
    /// not yet known.
    #[must_use]
    pub fn display_scale(&self) -> Option<f64> {
        // SAFETY: see the module safety note.
        let scale = unsafe { self.traitCollection().displayScale() };
        (scale > 0.0).then_some(scale)
    }

    /// The distances from each edge within which content is obscured by bars,
    /// the status bar, or the rounded corners and sensor housing of the
    /// screen.
    #[must_use]
    pub fn safe_area_insets(&self) -> EdgeInsets {
        let UIEdgeInsets {
            top,
            left,
            bottom,
            right,
        } = self.safeAreaInsets();
        EdgeInsets::new(top, left, bottom, right)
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

    /// Tells the resize handler about the current size, once per size.
    fn report_size(&self) {
        let size = self.bounds().size;
        if self.ivars().reported_size.replace(size) == size {
            return;
        }
        let handler = self.ivars().resize.borrow().clone();
        if let Some(handler) = handler {
            handler(self, size.into());
        }
    }

    /// `UIKit`'s hit test, extended for a window root: when no subview claims
    /// the point, each subview is asked again, topmost first, with the point
    /// in its own coordinates, so content placed outside the root's bounds
    /// (into the safe area, say) still receives touches.
    fn default_hit_test(
        &self,
        point: CGPoint,
        event: Option<&UIEvent>,
    ) -> Option<Retained<UIView>> {
        // SAFETY: see the module safety note.
        let hit: Option<Retained<UIView>> =
            unsafe { msg_send![super(self), hitTest: point, withEvent: event] };
        let this: &UIView = self;
        if !self.ivars().fills_window.get() || !hit.as_deref().is_some_and(|hit| ptr::eq(hit, this))
        {
            return hit;
        }
        self.subviews()
            .to_vec()
            .into_iter()
            .rev()
            .find_map(|subview| {
                subview.hitTest_withEvent(self.convertPoint_toView(point, Some(&*subview)), event)
            })
            .or(hit)
    }
}

/// A host view for a controller at a window's root site.
///
/// It always fills its window, reports its window's safe-area insets,
/// and extends hit testing to subviews placed outside its bounds.
/// Embedded sites use [`HostView::new`], which keeps the bounds its native
/// parent assigns.
#[must_use]
pub fn window_root(mtm: MainThreadMarker) -> Retained<HostView> {
    HostView::with_ivars(
        mtm,
        Rect::ZERO,
        HostViewIvars {
            fills_window: Cell::new(true),
            ..HostViewIvars::default()
        },
    )
}

struct AccessibleChildElementIvars {
    container: Weak<HostView>,
    local_frame: Cell<Rect>,
    disabled: Cell<bool>,
    activate: RefCell<Option<Rc<dyn Fn()>>>,
}

define_class!(
    // SAFETY: `UIAccessibilityElement`'s designated initializer is
    // `initWithAccessibilityContainer:`, which `AccessibleChildElement::new`
    // calls, and the class does not implement `Drop`.
    #[unsafe(super(UIAccessibilityElement))]
    #[name = "CocoaUiAccessibleChildElement"]
    #[thread_kind = MainThreadOnly]
    #[ivars = AccessibleChildElementIvars]
    struct AccessibleChildElement;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UIAccessibilityElement`
    // subclass.
    unsafe impl NSObjectProtocol for AccessibleChildElement {}

    impl AccessibleChildElement {
        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame(&self) -> CGRect {
            guarded("AccessibleChildElement accessibilityFrame", || {
                self.ivars().container.load().map_or(CGRect::ZERO, |host| {
                    UIAccessibilityConvertFrameToScreenCoordinates(
                        self.ivars().local_frame.get().into(),
                        &host,
                    )
                })
            })
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(accessibilityActivate))]
        fn accessibility_activate(&self) -> bool {
            guarded("AccessibleChildElement accessibilityActivate", || {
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
    }
);

impl AccessibleChildElement {
    fn new(container: &HostView) -> Retained<Self> {
        let mtm = MainThreadMarker::from(container);
        let this = Self::alloc(mtm).set_ivars(AccessibleChildElementIvars {
            container: Weak::new(container),
            local_frame: Cell::new(Rect::ZERO),
            disabled: Cell::new(false),
            activate: RefCell::new(None),
        });
        // SAFETY: `initWithAccessibilityContainer:` is the designated
        // initializer; `container` is a live `HostView` (`UIView`).
        let this: Retained<Self> =
            unsafe { msg_send![super(this), initWithAccessibilityContainer: container] };
        this.setIsAccessibilityElement(true);
        this
    }

    fn apply(&self, spec: &ChildElement) {
        self.ivars().local_frame.set(spec.frame);
        self.ivars().disabled.set(spec.disabled);
        self.ivars().activate.replace(spec.activate.clone());

        let label = spec.label.as_deref().map(NSString::from_str);
        self.setAccessibilityLabel(label.as_deref());

        let value = spec
            .checked
            .map(|checked| match checked {
                Checked::Unchecked => "Unchecked",
                Checked::Checked => "Checked",
                Checked::Mixed => "Mixed",
            })
            .or(spec.value.as_deref())
            .map(NSString::from_str);
        self.setAccessibilityValue(value.as_deref());

        let hint =
            crate::accessibility::state_announcement(spec.invalid.as_deref(), spec.busy, None)
                .map(|text| NSString::from_str(&text));
        self.setAccessibilityHint(hint.as_deref());

        let mut traits = crate::accessibility::traits(spec.role).unwrap_or(0);
        // SAFETY: UIKit trait bit constants are immutable globals.
        let (not_enabled, selected_trait) =
            unsafe { (UIAccessibilityTraitNotEnabled, UIAccessibilityTraitSelected) };
        if spec.disabled {
            traits |= not_enabled;
        }
        if spec.selected {
            traits |= selected_trait;
        }
        self.setAccessibilityTraits(traits);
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
