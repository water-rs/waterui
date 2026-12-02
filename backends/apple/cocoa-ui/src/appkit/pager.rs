//! The `AppKit` paging container: a horizontally paged `NSScrollView`
//! composition with snapping on scroll end and an accessible page indicator.
//!
//! # Safety
//!
//! `unsafe` here subclasses `NSView` for the paged container, its flipped
//! document canvas, and the accessible page indicator, calls `super`, and
//! invokes `AppKit` / `NSAccessibility` methods. All classes are marked
//! `MainThreadOnly` and constructed with [`MainThreadMarker`], and every
//! callback into Rust runs inside [`crate::callback::guarded`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAccessibilitySliderRole, NSAnimationContext, NSBezierPath, NSBorderType, NSColor, NSEvent,
    NSScrollElasticity, NSScrollView, NSScrollViewDidEndLiveScrollNotification, NSView,
};
use objc2_foundation::{NSCopying, NSNumber, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use crate::callback::guarded;
use crate::notification::{NotificationName, NotificationObserver, observe_object};

/// Inactive indicator dot diameter in points.
const DOT_SIZE: f64 = 7.0;
/// Active indicator pill width in points.
const ACTIVE_DOT_WIDTH: f64 = 14.0;
/// Spacing between dots in points.
const DOT_SPACING: f64 = 7.0;
/// Horizontal padding inside the indicator backdrop capsule.
const INDICATOR_PAD_X: f64 = 10.0;
/// Vertical padding inside the indicator backdrop capsule.
const INDICATOR_PAD_Y: f64 = 5.0;
/// Bottom inset of the page indicator inside the pager viewport.
const INDICATOR_BOTTOM_INSET: f64 = 12.0;

type SelectHandler = Rc<dyn Fn(usize)>;

/// Flipped document view inside the pager's `NSScrollView` so pages align at `(x, 0)`.
#[derive(Debug, Default)]
struct PagerDocumentIvars;

define_class!(
    #[unsafe(super(NSView))]
    #[name = "CocoaUiPagerDocumentView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = PagerDocumentIvars]
    #[derive(Debug)]
    struct PagerDocumentView;

    unsafe impl NSObjectProtocol for PagerDocumentView {}

    impl PagerDocumentView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl PagerDocumentView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PagerDocumentIvars);
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }
}

/// Accessible page-indicator control drawn above the bottom edge of [`PagerView`].
struct PageIndicatorIvars {
    page_count: Cell<usize>,
    current_page: Cell<usize>,
    on_select: RefCell<Option<SelectHandler>>,
}

impl fmt::Debug for PageIndicatorIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageIndicatorIvars")
            .field("page_count", &self.page_count.get())
            .field("current_page", &self.current_page.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    #[unsafe(super(NSView))]
    #[name = "CocoaUiPageIndicatorView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = PageIndicatorIvars]
    #[derive(Debug)]
    struct PageIndicatorView;

    unsafe impl NSObjectProtocol for PageIndicatorView {}

    impl PageIndicatorView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            guarded("PageIndicatorView drawRect:", || {
                let count = self.ivars().page_count.get();
                if count <= 1 {
                    return;
                }
                let current = self.ivars().current_page.get().min(count - 1);
                let bounds = self.bounds();
                let radius = bounds.size.height * 0.5;
                let bg = NSColor::controlBackgroundColor().colorWithAlphaComponent(0.75);
                bg.setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius)
                    .fill();

                let active = NSColor::controlAccentColor();
                let inactive = NSColor::secondaryLabelColor().colorWithAlphaComponent(0.45);
                let mut cursor_x = INDICATOR_PAD_X;
                for index in 0..count {
                    let width = if index == current {
                        ACTIVE_DOT_WIDTH
                    } else {
                        DOT_SIZE
                    };
                    let rect = NSRect::new(
                        NSPoint::new(cursor_x, INDICATOR_PAD_Y),
                        NSSize::new(width, DOT_SIZE),
                    );
                    if index == current {
                        active.setFill();
                    } else {
                        inactive.setFill();
                    }
                    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        rect,
                        DOT_SIZE * 0.5,
                        DOT_SIZE * 0.5,
                    )
                    .fill();
                    cursor_x += width + DOT_SPACING;
                }
            });
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            guarded("PageIndicatorView mouseDown:", || {
                let count = self.ivars().page_count.get();
                if count <= 1 {
                    return;
                }
                let local = self.convertPoint_fromView(event.locationInWindow(), None);
                let current = self.ivars().current_page.get().min(count - 1);
                if let Some(target) = hit_dot_index(local.x, count, current) {
                    self.notify_select(target);
                }
            });
        }

        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool {
            self.ivars().page_count.get() > 0 && !self.isHidden()
        }

        #[unsafe(method_id(accessibilityRole))]
        fn accessibility_role(&self) -> Retained<NSString> {
            // SAFETY: `NSAccessibilitySliderRole` is a constant `AppKit` role string.
            unsafe { NSAccessibilitySliderRole }.copy()
        }

        #[unsafe(method_id(accessibilityLabel))]
        fn accessibility_label(&self) -> Retained<NSString> {
            NSString::from_str("Page indicator")
        }

        #[unsafe(method_id(accessibilityValue))]
        fn accessibility_value(&self) -> Retained<NSString> {
            let count = self.ivars().page_count.get();
            let current = self
                .ivars()
                .current_page
                .get()
                .min(count.saturating_sub(1));
            let text = if count == 0 {
                String::from("Page 0 of 0")
            } else {
                format!("Page {} of {count}", current + 1)
            };
            NSString::from_str(&text)
        }

        #[unsafe(method_id(accessibilityMinValue))]
        fn accessibility_min_value(&self) -> Retained<NSNumber> {
            NSNumber::new_usize(1)
        }

        #[unsafe(method_id(accessibilityMaxValue))]
        fn accessibility_max_value(&self) -> Retained<NSNumber> {
            NSNumber::new_usize(self.ivars().page_count.get().max(1))
        }

        #[unsafe(method(accessibilityPerformIncrement))]
        fn accessibility_perform_increment(&self) -> bool {
            guarded("PageIndicatorView accessibilityPerformIncrement", || {
                let count = self.ivars().page_count.get();
                if count <= 1 {
                    return false;
                }
                let current = self.ivars().current_page.get().min(count - 1);
                let next = (current + 1).min(count - 1);
                if next == current {
                    return false;
                }
                self.notify_select(next);
                true
            })
        }

        #[unsafe(method(accessibilityPerformDecrement))]
        fn accessibility_perform_decrement(&self) -> bool {
            guarded("PageIndicatorView accessibilityPerformDecrement", || {
                let count = self.ivars().page_count.get();
                if count <= 1 {
                    return false;
                }
                let current = self.ivars().current_page.get().min(count - 1);
                let prev = current.saturating_sub(1);
                if prev == current {
                    return false;
                }
                self.notify_select(prev);
                true
            })
        }
    }
);

impl PageIndicatorView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PageIndicatorIvars {
            page_count: Cell::new(0),
            current_page: Cell::new(0),
            on_select: RefCell::new(None),
        });
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }

    fn set_state(&self, count: usize, current: usize) {
        self.ivars().page_count.set(count);
        self.ivars()
            .current_page
            .set(current.min(count.saturating_sub(1)));
        self.setNeedsDisplay(true);
    }

    fn set_on_select(&self, handler: SelectHandler) {
        *self.ivars().on_select.borrow_mut() = Some(handler);
    }

    fn notify_select(&self, index: usize) {
        self.ivars().current_page.set(index);
        self.setNeedsDisplay(true);
        let handler = self.ivars().on_select.borrow().clone();
        if let Some(handler) = handler {
            handler(index);
        }
    }

    fn preferred_size(&self) -> NSSize {
        let count = self.ivars().page_count.get();
        if count == 0 {
            return NSSize::ZERO;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "page count fits comfortably in f64 mantissa"
        )]
        let inactive = count.saturating_sub(1) as f64;
        let dots_width = inactive.mul_add(DOT_SIZE + DOT_SPACING, ACTIVE_DOT_WIDTH);
        NSSize::new(
            INDICATOR_PAD_X.mul_add(2.0, dots_width),
            INDICATOR_PAD_Y.mul_add(2.0, DOT_SIZE),
        )
    }
}

fn hit_dot_index(x: f64, count: usize, current: usize) -> Option<usize> {
    let mut cursor_x = INDICATOR_PAD_X;
    for index in 0..count {
        let width = if index == current {
            ACTIVE_DOT_WIDTH
        } else {
            DOT_SIZE
        };
        let half_gap = DOT_SPACING * 0.5;
        if x >= cursor_x - half_gap && x <= cursor_x + width + half_gap {
            return Some(index);
        }
        cursor_x += width + DOT_SPACING;
    }
    None
}

/// Per-instance state for [`PagerView`].
pub struct PagerViewIvars {
    scroll: Retained<NSScrollView>,
    document: Retained<PagerDocumentView>,
    indicator: Retained<PageIndicatorView>,
    pages: RefCell<Vec<Retained<NSView>>>,
    current_page: Cell<usize>,
    show_page_indicator: Cell<bool>,
    on_select: RefCell<Option<SelectHandler>>,
    observers: RefCell<Vec<NotificationObserver>>,
}

impl fmt::Debug for PagerViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerViewIvars")
            .field("page_count", &self.pages.borrow().len())
            .field("current_page", &self.current_page.get())
            .field("show_page_indicator", &self.show_page_indicator.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    #[unsafe(super(NSView))]
    #[name = "CocoaUiPagerView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = PagerViewIvars]
    #[derive(Debug)]
    /// An `AppKit` horizontal paging container with page snapping and an
    /// accessible page indicator.
    pub struct PagerView;

    unsafe impl NSObjectProtocol for PagerView {}

    impl PagerView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(layout))]
        fn layout_override(&self) {
            guarded("PagerView layout", || {
                // SAFETY: `layout` is a standard `NSView` method.
                let _: () = unsafe { msg_send![super(self), layout] };
                self.layout_subviews();
            });
        }
    }
);

impl PagerView {
    /// Creates an empty horizontal `AppKit` pager view.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
        scroll.setHasHorizontalScroller(false);
        scroll.setHasVerticalScroller(false);
        scroll.setDrawsBackground(false);
        scroll.setBorderType(NSBorderType::NoBorder);
        scroll.setHorizontalScrollElasticity(NSScrollElasticity::Allowed);
        scroll.setVerticalScrollElasticity(NSScrollElasticity::None);

        let document = PagerDocumentView::new(mtm);
        scroll.setDocumentView(Some(&document));

        let indicator = PageIndicatorView::new(mtm);

        let this = Self::alloc(mtm).set_ivars(PagerViewIvars {
            scroll: scroll.clone(),
            document,
            indicator: indicator.clone(),
            pages: RefCell::new(Vec::new()),
            current_page: Cell::new(0),
            show_page_indicator: Cell::new(true),
            on_select: RefCell::new(None),
            observers: RefCell::new(Vec::new()),
        });
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.addSubview(&scroll);
        this.addSubview(&indicator);

        let weak_for_indicator = objc2::rc::Weak::from_retained(&this);
        indicator.set_on_select(Rc::new(move |index| {
            if let Some(pager) = weak_for_indicator.load() {
                pager.select_from_user(index, true);
            }
        }));

        let weak_for_scroll = objc2::rc::Weak::from_retained(&this);
        // SAFETY: `NSScrollViewDidEndLiveScrollNotification` is an `AppKit` notification constant.
        let end_live_scroll_name =
            NotificationName::new(&unsafe { NSScrollViewDidEndLiveScrollNotification }.to_string());
        let observer = observe_object(mtm, &end_live_scroll_name, &scroll, move || {
            if let Some(pager) = weak_for_scroll.load() {
                let origin_x = pager.ivars().scroll.contentView().bounds().origin.x;
                pager.snap_to_scroll_offset(origin_x);
            }
        });
        this.ivars().observers.borrow_mut().push(observer);
        this
    }

    /// Replaces the ordered list of page views and anchors at `selected_index`.
    pub fn set_pages(&self, views: &[Retained<NSView>], selected_index: usize) {
        let document = &self.ivars().document;
        {
            let mut pages = self.ivars().pages.borrow_mut();
            for existing in pages.drain(..) {
                if !views
                    .iter()
                    .any(|next| Retained::as_ptr(next) == Retained::as_ptr(&existing))
                {
                    existing.removeFromSuperview();
                }
            }
            for view in views {
                // SAFETY: `superview` is called on the main thread on a valid `NSView`.
                let current_parent = unsafe { view.superview() };
                if current_parent.is_none_or(|parent| {
                    Retained::as_ptr(&parent) != Retained::as_ptr(document).cast()
                }) {
                    view.removeFromSuperview();
                    document.addSubview(view);
                }
            }
            pages.extend(views.iter().cloned());
        }
        let clamped = selected_index.min(views.len().saturating_sub(1));
        self.ivars().current_page.set(clamped);
        self.sync_indicator();
        self.layout_subviews();
    }

    /// Scrolls the pager to `index`, optionally animating the transition.
    pub fn set_current_page(&self, index: usize, animated: bool) {
        let count = self.page_count();
        if count == 0 {
            self.ivars().current_page.set(0);
            self.sync_indicator();
            return;
        }
        let clamped = index.min(count - 1);
        self.ivars().current_page.set(clamped);
        self.sync_indicator();
        self.scroll_to_index(clamped, animated);
    }

    /// Controls whether the page indicator is shown.
    pub fn set_show_page_indicator(&self, show: bool) {
        self.ivars().show_page_indicator.set(show);
        self.sync_indicator();
    }

    /// Registers a callback invoked when the user swipes, snaps, or adjusts the indicator.
    pub fn on_select(&self, handler: impl Fn(usize) + 'static) {
        *self.ivars().on_select.borrow_mut() = Some(Rc::new(handler));
    }

    /// Returns the currently selected page index.
    #[must_use]
    pub fn current_page(&self) -> usize {
        self.ivars().current_page.get()
    }

    /// Returns the number of mounted pages.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.ivars().pages.borrow().len()
    }

    /// Returns the underlying accessible page indicator view.
    #[must_use]
    pub fn indicator_view(&self) -> Retained<NSView> {
        Retained::into_super(self.ivars().indicator.clone())
    }

    /// Snaps from horizontal scroll offset `offset_x` to the nearest page,
    /// animating the scroll origin and notifying `on_select` if the page changed.
    pub fn snap_to_scroll_offset(&self, offset_x: f64) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let width = self.bounds().size.width;
        if width <= 0.0 {
            return;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "page index is clamped into 0..count"
        )]
        let target = (offset_x / width).round().clamp(0.0, (count - 1) as f64) as usize;
        self.select_from_user(target, true);
    }

    fn select_from_user(&self, index: usize, animated: bool) {
        let count = self.page_count();
        if count == 0 {
            return;
        }
        let clamped = index.min(count - 1);
        let changed = self.ivars().current_page.replace(clamped) != clamped;
        self.sync_indicator();
        self.scroll_to_index(clamped, animated);
        if changed {
            let handler = self.ivars().on_select.borrow().clone();
            if let Some(handler) = handler {
                handler(clamped);
            }
        }
    }

    fn sync_indicator(&self) {
        let count = self.page_count();
        let current = self.ivars().current_page.get();
        let show = self.ivars().show_page_indicator.get();
        let indicator = &self.ivars().indicator;
        indicator.set_state(count, current);
        indicator.setHidden(!show || count == 0);
        self.layout_indicator();
    }

    fn layout_subviews(&self) {
        let bounds = self.bounds();
        self.ivars().scroll.setFrame(bounds);

        let pages = self.ivars().pages.borrow();
        let count = pages.len();
        #[expect(
            clippy::cast_precision_loss,
            reason = "page count fits comfortably in f64 mantissa"
        )]
        let total_width = bounds.size.width * count as f64;
        self.ivars().document.setFrame(NSRect::new(
            NSPoint::ZERO,
            NSSize::new(total_width, bounds.size.height),
        ));
        for (index, view) in pages.iter().enumerate() {
            #[expect(
                clippy::cast_precision_loss,
                reason = "page index fits comfortably in f64 mantissa"
            )]
            let x = bounds.size.width * index as f64;
            view.setFrame(NSRect::new(
                NSPoint::new(x, 0.0),
                NSSize::new(bounds.size.width, bounds.size.height),
            ));
        }
        drop(pages);

        self.scroll_to_index(self.ivars().current_page.get(), false);
        self.layout_indicator();
    }

    fn layout_indicator(&self) {
        let bounds = self.bounds();
        let indicator = &self.ivars().indicator;
        let size = indicator.preferred_size();
        let x = (bounds.size.width - size.width) * 0.5;
        let y = (bounds.size.height - INDICATOR_BOTTOM_INSET - size.height).max(0.0);
        indicator.setFrame(NSRect::new(NSPoint::new(x, y), size));
    }

    fn scroll_to_index(&self, index: usize, animated: bool) {
        let width = self.bounds().size.width;
        if width <= 0.0 {
            return;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "page index fits comfortably in f64 mantissa"
        )]
        let target = NSPoint::new(width * index as f64, 0.0);
        let clip_view = self.ivars().scroll.contentView();
        if animated {
            NSAnimationContext::beginGrouping();
            NSAnimationContext::currentContext().setDuration(0.25);
            // SAFETY: `animator` returns the `NSClipView` animation proxy accepting `setBoundsOrigin:`.
            unsafe {
                let proxy: Retained<AnyObject> = msg_send![&*clip_view, animator];
                let _: () = msg_send![&*proxy, setBoundsOrigin: target];
            }
            NSAnimationContext::endGrouping();
        } else {
            clip_view.scrollToPoint(target);
            self.ivars().scroll.reflectScrolledClipView(&clip_view);
        }
    }
}
