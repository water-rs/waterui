//! The `AppKit` resizable split container: a native `NSSplitView` with
//! per-pane minimum sizes, thin/thick divider styles, and two-way divider
//! fraction synchronization.
//!
//! # Safety
//!
//! The `unsafe` here subclasses `NSSplitView` and implements
//! `NSSplitViewDelegate` on the main thread, forwarding to `super` and calling
//! `AppKit` APIs gated by `MainThreadOnly` / [`MainThreadMarker`] and
//! [`crate::callback::guarded`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSResponder, NSSplitView, NSSplitViewDelegate, NSSplitViewDividerStyle, NSView,
};
use objc2_core_foundation::{CGFloat, CGPoint, CGRect, CGSize};
use objc2_foundation::{NSInteger, NSNotification, NSObject, NSObjectProtocol};

use crate::callback::guarded;

type ChangeHandler = Rc<dyn Fn(Vec<f32>)>;

struct SplitDelegateIvars {
    min_sizes: RefCell<Vec<f32>>,
    fractions: RefCell<Vec<f32>>,
    syncing: Cell<bool>,
    on_change: RefCell<Option<ChangeHandler>>,
}

impl fmt::Debug for SplitDelegateIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SplitDelegateIvars")
            .field("pane_count", &self.min_sizes.borrow().len())
            .field("syncing", &self.syncing.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `NSObject`'s designated initializer is `init`; `SplitDelegate::new`
    // calls it and the class does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "CocoaUiResizableSplitDelegate"]
    #[thread_kind = MainThreadOnly]
    #[ivars = SplitDelegateIvars]
    #[derive(Debug)]
    struct SplitDelegate;

    // SAFETY: `NSObjectProtocol` adds no extra invariants.
    unsafe impl NSObjectProtocol for SplitDelegate {}

    // SAFETY: all methods read only main-thread ivars and `split_view` geometry.
    unsafe impl NSSplitViewDelegate for SplitDelegate {
        #[unsafe(method(splitView:constrainMinCoordinate:ofSubviewAt:))]
        fn constrain_min_coordinate(
            &self,
            split_view: &NSSplitView,
            proposed_min: CGFloat,
            divider_index: NSInteger,
        ) -> CGFloat {
            guarded("SplitDelegate constrainMinCoordinate", || {
                let Ok(index) = usize::try_from(divider_index) else {
                    return proposed_min;
                };
                let mins = self.ivars().min_sizes.borrow();
                let Some(&leading_min) = mins.get(index) else {
                    return proposed_min;
                };
                let origin = subview_leading_origin(split_view, index);
                proposed_min.max(origin + f64::from(leading_min.max(0.0)))
            })
        }

        #[unsafe(method(splitView:constrainMaxCoordinate:ofSubviewAt:))]
        fn constrain_max_coordinate(
            &self,
            split_view: &NSSplitView,
            proposed_max: CGFloat,
            divider_index: NSInteger,
        ) -> CGFloat {
            guarded("SplitDelegate constrainMaxCoordinate", || {
                let Ok(index) = usize::try_from(divider_index) else {
                    return proposed_max;
                };
                let mins = self.ivars().min_sizes.borrow();
                let Some(&trailing_min) = mins.get(index + 1) else {
                    return proposed_max;
                };
                let trailing_end = subview_trailing_end(split_view, index + 1);
                let thickness = split_view.dividerThickness();
                let limit = (trailing_end - f64::from(trailing_min.max(0.0)) - thickness).max(0.0);
                proposed_max.min(limit)
            })
        }

        #[unsafe(method(splitViewDidResizeSubviews:))]
        fn did_resize_subviews(&self, notification: &NSNotification) {
            guarded("SplitDelegate splitViewDidResizeSubviews", || {
                if self.ivars().syncing.get() {
                    return;
                }
                let Some(object) = notification.object() else {
                    return;
                };
                let Ok(split_view) = object.downcast::<NSSplitView>() else {
                    return;
                };
                let Some(fractions) = compute_current_fractions(&split_view) else {
                    return;
                };
                self.ivars().fractions.borrow_mut().clone_from(&fractions);
                let handler = self.ivars().on_change.borrow().clone();
                if let Some(handler) = handler {
                    handler(fractions);
                }
            });
        }
    }
);

impl SplitDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SplitDelegateIvars {
            min_sizes: RefCell::new(Vec::new()),
            fractions: RefCell::new(Vec::new()),
            syncing: Cell::new(false),
            on_change: RefCell::new(None),
        });
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

fn subview_leading_origin(split_view: &NSSplitView, index: usize) -> f64 {
    let subviews = split_view.subviews();
    if index >= subviews.len() {
        return 0.0;
    }
    let frame = subviews.objectAtIndex(index).frame();
    if split_view.isVertical() {
        frame.origin.x
    } else {
        frame.origin.y
    }
}

fn subview_trailing_end(split_view: &NSSplitView, index: usize) -> f64 {
    let subviews = split_view.subviews();
    if index >= subviews.len() {
        let bounds = split_view.bounds();
        return if split_view.isVertical() {
            bounds.size.width
        } else {
            bounds.size.height
        };
    }
    let frame = subviews.objectAtIndex(index).frame();
    if split_view.isVertical() {
        frame.origin.x + frame.size.width
    } else {
        frame.origin.y + frame.size.height
    }
}

fn compute_current_fractions(split_view: &NSSplitView) -> Option<Vec<f32>> {
    let subviews = split_view.subviews();
    let count = subviews.len();
    if count < 2 {
        return None;
    }
    let is_vertical_dividers = split_view.isVertical();
    let bounds = split_view.bounds();
    let total = if is_vertical_dividers {
        bounds.size.width
    } else {
        bounds.size.height
    };
    #[allow(clippy::cast_precision_loss)]
    let total_dividers = ((count - 1) as f64) * split_view.dividerThickness();
    let available = total - total_dividers;
    if available <= 0.0 {
        return None;
    }
    let mut fractions = Vec::with_capacity(count - 1);
    let mut accum = 0.0_f64;
    for idx in 0..(count - 1) {
        let frame = subviews.objectAtIndex(idx).frame();
        let extent = if is_vertical_dividers {
            frame.size.width
        } else {
            frame.size.height
        };
        accum += extent.max(0.0);
        #[allow(clippy::cast_possible_truncation)]
        let frac = (accum / available).clamp(0.0, 1.0) as f32;
        fractions.push(frac);
    }
    Some(fractions)
}

/// Per-instance state for [`ResizableSplitView`].
pub struct ResizableSplitViewIvars {
    delegate: Retained<SplitDelegate>,
    panes: RefCell<Vec<Retained<NSView>>>,
}

impl fmt::Debug for ResizableSplitViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResizableSplitViewIvars")
            .field("pane_count", &self.panes.borrow().len())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `NSSplitView`'s designated initializer is `initWithFrame:`;
    // `ResizableSplitView::new` calls it and the class does not implement `Drop`.
    #[unsafe(super(NSSplitView, NSView, NSResponder, NSObject))]
    #[name = "CocoaUiResizableSplitView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = ResizableSplitViewIvars]
    #[derive(Debug)]
    /// An `AppKit` `NSSplitView` driving a `ResizableSplit`.
    pub struct ResizableSplitView;

    // SAFETY: `NSObjectProtocol` adds no extra invariants.
    unsafe impl NSObjectProtocol for ResizableSplitView {}

    impl ResizableSplitView {
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, new_size: CGSize) {
            guarded("ResizableSplitView setFrameSize:", || {
                // SAFETY: forwarding `setFrameSize:` to `NSSplitView`.
                let _: () = unsafe { msg_send![super(self), setFrameSize: new_size] };
                let fractions = self.ivars().delegate.ivars().fractions.borrow().clone();
                self.apply_fractions_internal(&fractions);
            });
        }
    }
);

impl ResizableSplitView {
    /// Creates an empty `AppKit` `NSSplitView`.
    ///
    /// Pass `vertical_dividers = true` for side-by-side panes (horizontal split)
    /// and `false` for stacked panes (vertical split).
    #[must_use]
    pub fn new(
        mtm: MainThreadMarker,
        vertical_dividers: bool,
        thick_divider: bool,
    ) -> Retained<Self> {
        let delegate = SplitDelegate::new(mtm);
        let this = Self::alloc(mtm).set_ivars(ResizableSplitViewIvars {
            delegate: delegate.clone(),
            panes: RefCell::new(Vec::new()),
        });
        // SAFETY: `initWithFrame:` is `NSView`/`NSSplitView`'s designated initializer.
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: CGRect::new(CGPoint::ZERO, CGSize::ZERO)]
        };
        this.setVertical(vertical_dividers);
        this.setDividerStyle(if thick_divider {
            NSSplitViewDividerStyle::Thick
        } else {
            NSSplitViewDividerStyle::Thin
        });
        this.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        this
    }

    /// Replaces the split view's panes, minimum sizes, and initial divider fractions.
    pub fn set_panes(&self, views: &[Retained<NSView>], min_sizes: &[f32], fractions: &[f32]) {
        self.ivars().delegate.ivars().syncing.set(true);
        for old in self.ivars().panes.borrow().iter() {
            old.removeFromSuperview();
        }
        *self.ivars().panes.borrow_mut() = views.to_vec();
        *self.ivars().delegate.ivars().min_sizes.borrow_mut() = min_sizes.to_vec();
        *self.ivars().delegate.ivars().fractions.borrow_mut() = fractions.to_vec();
        for view in views {
            self.addSubview(view);
        }
        self.adjustSubviews();
        self.ivars().delegate.ivars().syncing.set(false);
        self.apply_fractions_internal(fractions);
    }

    /// Updates divider positions from normalized fractions in `0.0..=1.0`.
    pub fn set_fractions(&self, fractions: &[f32]) {
        *self.ivars().delegate.ivars().fractions.borrow_mut() = fractions.to_vec();
        self.apply_fractions_internal(fractions);
    }

    /// Moves a single divider to `position` in points, notifying `on_change`.
    pub fn set_divider_position(&self, divider_index: usize, position: f64) {
        if let Ok(idx) = NSInteger::try_from(divider_index) {
            self.setPosition_ofDividerAtIndex(position, idx);
        }
    }

    /// Registers a callback invoked when the user drags a divider.
    pub fn on_change(&self, handler: impl Fn(Vec<f32>) + 'static) {
        *self.ivars().delegate.ivars().on_change.borrow_mut() = Some(Rc::new(handler));
    }

    /// Returns the number of mounted panes.
    #[must_use]
    pub fn pane_count(&self) -> usize {
        self.ivars().panes.borrow().len()
    }

    /// Returns whether dividers are drawn vertically (side-by-side panes).
    #[must_use]
    pub fn is_vertical_dividers(&self) -> bool {
        self.isVertical()
    }

    /// Returns the native divider thickness in logical points.
    #[must_use]
    pub fn divider_thickness(&self) -> f64 {
        self.dividerThickness()
    }

    /// Returns the current normalized divider fractions.
    #[must_use]
    pub fn fractions(&self) -> Vec<f32> {
        compute_current_fractions(self)
            .unwrap_or_else(|| self.ivars().delegate.ivars().fractions.borrow().clone())
    }

    fn apply_fractions_internal(&self, fractions: &[f32]) {
        let count = self.ivars().panes.borrow().len();
        if count < 2 {
            return;
        }
        let bounds = self.bounds();
        let is_vertical_dividers = self.isVertical();
        let total = if is_vertical_dividers {
            bounds.size.width
        } else {
            bounds.size.height
        };
        if total <= 0.0 {
            return;
        }
        let thickness = self.dividerThickness();
        #[allow(clippy::cast_precision_loss)]
        let total_dividers = ((count - 1) as f64) * thickness;
        let available = (total - total_dividers).max(0.0);
        if available <= 0.0 {
            return;
        }
        let mins = self.ivars().delegate.ivars().min_sizes.borrow().clone();
        let resolved = resolve_fractions_clamped(fractions, &mins, available);
        self.ivars().delegate.ivars().syncing.set(true);
        let subviews = self.subviews();
        let mut cursor = 0.0_f64;
        let mut prev = 0.0_f64;
        for idx in 0..count {
            let next = resolved.get(idx).copied().map_or(1.0, f64::from);
            let extent = ((next - prev).max(0.0)) * available;
            if idx < subviews.len() {
                let frame = if is_vertical_dividers {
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
                subviews.objectAtIndex(idx).setFrame(frame);
            }
            cursor += extent + thickness;
            prev = next;
        }
        self.ivars().delegate.ivars().syncing.set(false);
    }
}

fn resolve_fractions_clamped(fractions: &[f32], mins: &[f32], available: f64) -> Vec<f32> {
    let n = mins.len();
    if n <= 1 {
        return Vec::new();
    }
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
    let total_min: f64 = min_f.iter().sum();
    if total_min > 1.0 {
        for value in &mut min_f {
            *value /= total_min;
        }
    }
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
