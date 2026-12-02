//! The `UIKit` resizable split container: panes separated by draggable,
//! accessible divider handles driven by `UIPanGestureRecognizer`.
//!
//! # Safety
//!
//! The `unsafe` here defines `UIView` subclasses on the main thread, forwards
//! `layoutSubviews` and accessibility overrides, and installs pan gesture
//! targets guarded by `MainThreadOnly` / [`MainThreadMarker`] and
//! [`crate::callback::guarded`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSObjectProtocol, NSString};
use objc2_ui_kit::{
    UIAccessibilityTraitAdjustable, UIColor, UIGestureRecognizerState, UIPanGestureRecognizer,
    UIView,
};

use crate::callback::guarded;

/// Visual thickness of a thin divider on `UIKit` in logical points.
const THIN_DIVIDER_THICKNESS: f64 = 1.0;
/// Visual thickness of a thick divider on `UIKit` in logical points.
const THICK_DIVIDER_THICKNESS: f64 = 8.0;
/// Minimum touch hit target along the split axis for a divider handle.
const MIN_TOUCH_HANDLE_EXTENT: f64 = 24.0;

type ChangeHandler = Rc<dyn Fn(Vec<f32>)>;
type AdjustHandler = Rc<dyn Fn(f32)>;

struct DividerHandleIvars {
    divider_index: usize,
    value_label: RefCell<String>,
    on_adjust: RefCell<Option<AdjustHandler>>,
}

impl fmt::Debug for DividerHandleIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DividerHandleIvars")
            .field("divider_index", &self.divider_index)
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `UIView`'s designated initializer is `initWithFrame:`;
    // `DividerHandle::new` calls it and the class does not implement `Drop`.
    #[unsafe(super(UIView))]
    #[name = "CocoaUiResizableSplitHandle"]
    #[thread_kind = MainThreadOnly]
    #[ivars = DividerHandleIvars]
    #[derive(Debug)]
    struct DividerHandle;

    // SAFETY: `NSObjectProtocol` adds no extra invariants.
    unsafe impl NSObjectProtocol for DividerHandle {}

    impl DividerHandle {
        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool {
            true
        }

        #[unsafe(method(accessibilityTraits))]
        fn accessibility_traits(&self) -> u64 {
            // SAFETY: `UIAccessibilityTraitAdjustable` is an immutable UIKit constant.
            unsafe { UIAccessibilityTraitAdjustable }
        }

        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label(&self) -> Retained<NSString> {
            NSString::from_str("Split divider")
        }

        #[unsafe(method_id(accessibilityValue))]
        fn accessibility_value(&self) -> Retained<NSString> {
            NSString::from_str(&self.ivars().value_label.borrow())
        }

        #[unsafe(method(accessibilityIncrement))]
        fn accessibility_increment(&self) {
            guarded("DividerHandle accessibilityIncrement", || {
                let handler = self.ivars().on_adjust.borrow().clone();
                if let Some(handler) = handler {
                    handler(0.05);
                }
            });
        }

        #[unsafe(method(accessibilityDecrement))]
        fn accessibility_decrement(&self) {
            guarded("DividerHandle accessibilityDecrement", || {
                let handler = self.ivars().on_adjust.borrow().clone();
                if let Some(handler) = handler {
                    handler(-0.05);
                }
            });
        }
    }
);

impl DividerHandle {
    fn new(mtm: MainThreadMarker, divider_index: usize) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DividerHandleIvars {
            divider_index,
            value_label: RefCell::new(String::from("50%")),
            on_adjust: RefCell::new(None),
        });
        // SAFETY: `initWithFrame:` is `UIView`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };
        this.setBackgroundColor(Some(&UIColor::separatorColor()));
        this
    }
}

/// Per-instance state for [`ResizableSplitView`].
pub struct ResizableSplitViewIvars {
    vertical_dividers: Cell<bool>,
    thick_divider: Cell<bool>,
    panes: RefCell<Vec<Retained<UIView>>>,
    handles: RefCell<Vec<Retained<DividerHandle>>>,
    min_sizes: RefCell<Vec<f32>>,
    fractions: RefCell<Vec<f32>>,
    drag_start_fraction: Cell<f32>,
    on_change: RefCell<Option<ChangeHandler>>,
}

impl fmt::Debug for ResizableSplitViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResizableSplitViewIvars")
            .field("pane_count", &self.panes.borrow().len())
            .field("vertical_dividers", &self.vertical_dividers.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `UIView`'s designated initializer is `initWithFrame:`;
    // `ResizableSplitView::new` calls it and the class does not implement `Drop`.
    #[unsafe(super(UIView))]
    #[name = "CocoaUiResizableSplitView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = ResizableSplitViewIvars]
    #[derive(Debug)]
    /// A `UIKit` resizable split container with draggable divider handles.
    pub struct ResizableSplitView;

    // SAFETY: `NSObjectProtocol` adds no extra invariants.
    unsafe impl NSObjectProtocol for ResizableSplitView {}

    impl ResizableSplitView {
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            guarded("ResizableSplitView layoutSubviews", || {
                // SAFETY: forwarding `layoutSubviews` to `UIView`.
                let _: () = unsafe { msg_send![super(self), layoutSubviews] };
                self.layout_panes_and_handles();
            });
        }

        #[unsafe(method(handlePan:))]
        fn handle_pan(&self, recognizer: &UIPanGestureRecognizer) {
            guarded("ResizableSplitView handlePan:", || {
                let Some(view) = recognizer.view() else {
                    return;
                };
                let Ok(handle) = view.downcast::<DividerHandle>() else {
                    return;
                };
                let divider_index = handle.ivars().divider_index;
                match recognizer.state() {
                    UIGestureRecognizerState::Began => {
                        let start = self
                            .ivars()
                            .fractions
                            .borrow()
                            .get(divider_index)
                            .copied()
                            .unwrap_or(0.5);
                        self.ivars().drag_start_fraction.set(start);
                    }
                    UIGestureRecognizerState::Changed | UIGestureRecognizerState::Ended => {
                        let available = self.available_extent();
                        if available <= 0.0 {
                            return;
                        }
                        let translation = recognizer.translationInView(Some(self));
                        let delta_pts = if self.ivars().vertical_dividers.get() {
                            translation.x
                        } else {
                            translation.y
                        };
                        #[allow(clippy::cast_possible_truncation)]
                        let proposed =
                            self.ivars().drag_start_fraction.get() + (delta_pts / available) as f32;
                        self.move_divider_to_fraction(divider_index, proposed, true);
                    }
                    _ => {}
                }
            });
        }
    }
);

impl ResizableSplitView {
    /// Creates an empty `UIKit` resizable split container.
    #[must_use]
    pub fn new(
        mtm: MainThreadMarker,
        vertical_dividers: bool,
        thick_divider: bool,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ResizableSplitViewIvars {
            vertical_dividers: Cell::new(vertical_dividers),
            thick_divider: Cell::new(thick_divider),
            panes: RefCell::new(Vec::new()),
            handles: RefCell::new(Vec::new()),
            min_sizes: RefCell::new(Vec::new()),
            fractions: RefCell::new(Vec::new()),
            drag_start_fraction: Cell::new(0.5),
            on_change: RefCell::new(None),
        });
        // SAFETY: `initWithFrame:` is `UIView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] }
    }

    /// Replaces the split view's panes, minimum sizes, and initial divider fractions.
    pub fn set_panes(&self, views: &[Retained<UIView>], min_sizes: &[f32], fractions: &[f32]) {
        let mtm = MainThreadMarker::from(self);
        for old in self.ivars().panes.borrow().iter() {
            old.removeFromSuperview();
        }
        for handle in self.ivars().handles.borrow().iter() {
            handle.removeFromSuperview();
        }

        let mut handles = Vec::with_capacity(views.len().saturating_sub(1));
        for view in views {
            self.addSubview(view);
        }
        let weak_self = objc2::rc::Weak::new(self);
        for idx in 0..views.len().saturating_sub(1) {
            let handle = DividerHandle::new(mtm, idx);
            let weak = weak_self.clone();
            *handle.ivars().on_adjust.borrow_mut() = Some(Rc::new(move |delta| {
                if let Some(split) = weak.load() {
                    let cur = split
                        .ivars()
                        .fractions
                        .borrow()
                        .get(idx)
                        .copied()
                        .unwrap_or(0.5);
                    split.move_divider_to_fraction(idx, cur + delta, true);
                }
            }));
            // SAFETY: `self` implements `handlePan:` and retains `handle`.
            let pan = unsafe {
                UIPanGestureRecognizer::initWithTarget_action(
                    UIPanGestureRecognizer::alloc(mtm),
                    Some(
                        std::ptr::from_ref::<Self>(self)
                            .cast::<AnyObject>()
                            .as_ref()
                            .unwrap_unchecked(),
                    ),
                    Some(sel!(handlePan:)),
                )
            };
            handle.addGestureRecognizer(&pan);
            self.addSubview(&handle);
            handles.push(handle);
        }

        *self.ivars().panes.borrow_mut() = views.to_vec();
        *self.ivars().handles.borrow_mut() = handles;
        *self.ivars().min_sizes.borrow_mut() = min_sizes.to_vec();
        *self.ivars().fractions.borrow_mut() = fractions.to_vec();
        self.layout_panes_and_handles();
    }

    /// Updates divider positions from normalized fractions in `0.0..=1.0`.
    pub fn set_fractions(&self, fractions: &[f32]) {
        *self.ivars().fractions.borrow_mut() = fractions.to_vec();
        self.layout_panes_and_handles();
    }

    /// Moves a single divider to `position` in points, notifying `on_change`.
    pub fn set_divider_position(&self, divider_index: usize, position: f64) {
        let available = self.available_extent();
        if available <= 0.0 {
            return;
        }
        let thickness = self.divider_thickness();
        #[allow(clippy::cast_precision_loss)]
        let leading_dividers = (divider_index as f64) * thickness;
        #[allow(clippy::cast_possible_truncation)]
        let proposed = ((position - leading_dividers) / available) as f32;
        self.move_divider_to_fraction(divider_index, proposed, true);
    }

    /// Registers a callback invoked when the user drags or adjusts a divider.
    pub fn on_change(&self, handler: impl Fn(Vec<f32>) + 'static) {
        *self.ivars().on_change.borrow_mut() = Some(Rc::new(handler));
    }

    /// Returns the number of mounted panes.
    #[must_use]
    pub fn pane_count(&self) -> usize {
        self.ivars().panes.borrow().len()
    }

    /// Returns whether dividers are vertical (side-by-side panes).
    #[must_use]
    pub fn is_vertical_dividers(&self) -> bool {
        self.ivars().vertical_dividers.get()
    }

    /// Returns the visual divider thickness in logical points.
    #[must_use]
    pub fn divider_thickness(&self) -> f64 {
        if self.ivars().thick_divider.get() {
            THICK_DIVIDER_THICKNESS
        } else {
            THIN_DIVIDER_THICKNESS
        }
    }

    /// Returns the current normalized divider fractions.
    #[must_use]
    pub fn fractions(&self) -> Vec<f32> {
        self.ivars().fractions.borrow().clone()
    }

    fn available_extent(&self) -> f64 {
        let count = self.ivars().panes.borrow().len();
        if count < 2 {
            return 0.0;
        }
        let bounds = self.bounds();
        let total = if self.ivars().vertical_dividers.get() {
            bounds.size.width
        } else {
            bounds.size.height
        };
        #[allow(clippy::cast_precision_loss)]
        let total_dividers = ((count - 1) as f64) * self.divider_thickness();
        (total - total_dividers).max(0.0)
    }

    fn move_divider_to_fraction(&self, divider_index: usize, proposed: f32, notify: bool) {
        let available = self.available_extent();
        let mins = self.ivars().min_sizes.borrow().clone();
        let current = self.ivars().fractions.borrow().clone();
        let mut resolved = resolve_fractions_clamped(&current, &mins, available);
        if divider_index >= resolved.len() || !proposed.is_finite() {
            return;
        }
        let min_f = normalized_mins(&mins, available);
        let left = if divider_index == 0 {
            0.0
        } else {
            f64::from(resolved[divider_index - 1])
        };
        let right = if divider_index + 1 < resolved.len() {
            f64::from(resolved[divider_index + 1])
        } else {
            1.0
        };
        let lower = (left + min_f[divider_index]).min(right);
        let upper = (right - min_f[divider_index + 1]).max(lower);
        #[allow(clippy::cast_possible_truncation)]
        let clamped = f64::from(proposed).clamp(lower, upper) as f32;
        resolved[divider_index] = clamped;
        self.ivars().fractions.borrow_mut().clone_from(&resolved);
        self.layout_panes_and_handles();
        if notify {
            let handler = self.ivars().on_change.borrow().clone();
            if let Some(handler) = handler {
                handler(resolved);
            }
        }
    }

    fn layout_panes_and_handles(&self) {
        let panes = self.ivars().panes.borrow();
        let handles = self.ivars().handles.borrow();
        let count = panes.len();
        if count == 0 {
            return;
        }
        let bounds = self.bounds();
        let vertical_dividers = self.ivars().vertical_dividers.get();
        let thickness = self.divider_thickness();
        let available = self.available_extent();
        let mins = self.ivars().min_sizes.borrow();
        let current = self.ivars().fractions.borrow();
        let resolved = resolve_fractions_clamped(&current, &mins, available);

        let mut cursor = 0.0_f64;
        let mut prev = 0.0_f64;
        for (idx, pane) in panes.iter().enumerate() {
            let next = resolved.get(idx).copied().map_or(1.0, f64::from);
            let extent = ((next - prev).max(0.0)) * available;
            let pane_frame = if vertical_dividers {
                CGRect::new(
                    CGPoint::new(cursor, 0.0),
                    CGSize::new(extent, bounds.size.height),
                )
            } else {
                CGRect::new(
                    CGPoint::new(0.0, cursor),
                    CGSize::new(bounds.size.width, extent),
                )
            };
            pane.setFrame(pane_frame);
            cursor += extent;

            if let Some(handle) = handles.get(idx) {
                let handle_extent = thickness.max(MIN_TOUCH_HANDLE_EXTENT);
                let pad = (handle_extent - thickness) * 0.5;
                let handle_frame = if vertical_dividers {
                    CGRect::new(
                        CGPoint::new(cursor - pad, 0.0),
                        CGSize::new(handle_extent, bounds.size.height),
                    )
                } else {
                    CGRect::new(
                        CGPoint::new(0.0, cursor - pad),
                        CGSize::new(bounds.size.width, handle_extent),
                    )
                };
                handle.setFrame(handle_frame);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let pct = (next.clamp(0.0, 1.0) * 100.0).round() as u32;
                *handle.ivars().value_label.borrow_mut() = format!("{pct}%");
                cursor += thickness;
            }
            prev = next;
        }
    }
}

fn normalized_mins(mins: &[f32], available: f64) -> Vec<f64> {
    let mut min_f: Vec<f64> = mins
        .iter()
        .map(|&m| {
            if m.is_finite() && m > 0.0 && available > 0.0 {
                (f64::from(m) / available).clamp(0.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    let total: f64 = min_f.iter().sum();
    if total > 1.0 {
        for v in &mut min_f {
            *v /= total;
        }
    }
    min_f
}

fn resolve_fractions_clamped(fractions: &[f32], mins: &[f32], available: f64) -> Vec<f32> {
    let n = mins.len();
    if n <= 1 {
        return Vec::new();
    }
    let min_f = normalized_mins(mins, available);
    let mut suffix = vec![0.0_f64; n + 1];
    for i in (0..n).rev() {
        suffix[i] = suffix[i + 1] + min_f[i];
    }
    let valid = fractions.len() == n - 1 && fractions.iter().all(|v| v.is_finite());
    let mut out = Vec::with_capacity(n - 1);
    let mut prev = 0.0_f64;
    #[allow(clippy::cast_precision_loss)]
    let denom = n as f64;
    for k in 0..(n - 1) {
        #[allow(clippy::cast_precision_loss)]
        let raw = if valid {
            f64::from(fractions[k])
        } else {
            ((k + 1) as f64) / denom
        };
        let lower = (prev + min_f[k]).clamp(0.0, 1.0);
        let upper = (1.0 - suffix[k + 1]).clamp(lower, 1.0);
        let clamped = raw.clamp(lower, upper);
        #[allow(clippy::cast_possible_truncation)]
        out.push(clamped as f32);
        prev = clamped;
    }
    out
}
