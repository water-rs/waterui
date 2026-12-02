//! The `UIKit` paging container: `UIPageViewController` with native scroll
//! snapping physics paired with a `UIPageControl` page indicator.
//!
//! # Safety
//!
//! `unsafe` here defines `UIView` and delegate subclasses conforming to
//! `UIPageViewControllerDataSource` and `UIPageViewControllerDelegate`, calls
//! `super`, and invokes main-thread-only `UIKit` APIs guarded by
//! `MainThreadOnly` / [`MainThreadMarker`] and [`crate::callback::guarded`].

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSInteger, NSObject, NSObjectProtocol, NSString};
use objc2_ui_kit::{
    UIControlEvents, UIPageControl, UIPageViewController, UIPageViewControllerDataSource,
    UIPageViewControllerDelegate, UIPageViewControllerNavigationDirection,
    UIPageViewControllerNavigationOrientation, UIPageViewControllerTransitionStyle, UIView,
    UIViewController,
};

use crate::callback::guarded;

/// Bottom inset of the `UIPageControl` above the bottom edge of the pager.
const INDICATOR_BOTTOM_INSET: f64 = 12.0;

type SelectHandler = Rc<dyn Fn(usize)>;

struct PagerDelegateIvars {
    controllers: RefCell<Vec<Retained<UIViewController>>>,
    on_transition: RefCell<Option<SelectHandler>>,
}

impl fmt::Debug for PagerDelegateIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerDelegateIvars")
            .field("count", &self.controllers.borrow().len())
            .finish_non_exhaustive()
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "CocoaUiPagerDelegate"]
    #[thread_kind = MainThreadOnly]
    #[ivars = PagerDelegateIvars]
    #[derive(Debug)]
    struct PagerDelegate;

    unsafe impl NSObjectProtocol for PagerDelegate {}

    unsafe impl UIPageViewControllerDataSource for PagerDelegate {
        #[unsafe(method_id(pageViewController:viewControllerBeforeViewController:))]
        fn view_controller_before(
            &self,
            _page_view_controller: &UIPageViewController,
            view_controller: &UIViewController,
        ) -> Option<Retained<UIViewController>> {
            guarded("PagerDelegate viewControllerBefore", || {
                let controllers = self.ivars().controllers.borrow();
                let index = controller_index(&controllers, view_controller)?;
                index
                    .checked_sub(1)
                    .and_then(|prev| controllers.get(prev).cloned())
            })
        }

        #[unsafe(method_id(pageViewController:viewControllerAfterViewController:))]
        fn view_controller_after(
            &self,
            _page_view_controller: &UIPageViewController,
            view_controller: &UIViewController,
        ) -> Option<Retained<UIViewController>> {
            guarded("PagerDelegate viewControllerAfter", || {
                let controllers = self.ivars().controllers.borrow();
                let index = controller_index(&controllers, view_controller)?;
                controllers.get(index + 1).cloned()
            })
        }
    }

    unsafe impl UIPageViewControllerDelegate for PagerDelegate {
        #[unsafe(method(pageViewController:didFinishAnimating:previousViewControllers:transitionCompleted:))]
        fn did_finish_animating(
            &self,
            page_view_controller: &UIPageViewController,
            _finished: bool,
            _previous: &NSArray<UIViewController>,
            completed: bool,
        ) {
            guarded("PagerDelegate didFinishAnimating", || {
                if !completed {
                    return;
                }
                let Some(visible) = page_view_controller.viewControllers() else {
                    return;
                };
                if visible.is_empty() {
                    return;
                }
                let current_vc = visible.objectAtIndex(0);
                let index = {
                    let controllers = self.ivars().controllers.borrow();
                    controller_index(&controllers, &current_vc)
                };
                if let Some(index) = index {
                    let handler = self.ivars().on_transition.borrow().clone();
                    if let Some(handler) = handler {
                        handler(index);
                    }
                }
            });
        }
    }
);

impl PagerDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PagerDelegateIvars {
            controllers: RefCell::new(Vec::new()),
            on_transition: RefCell::new(None),
        });
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

fn controller_index(
    controllers: &[Retained<UIViewController>],
    target: &UIViewController,
) -> Option<usize> {
    let target_ptr: *const UIViewController = target;
    controllers
        .iter()
        .position(|vc| Retained::as_ptr(vc) == target_ptr)
}

fn make_page_controller(mtm: MainThreadMarker, view: &UIView) -> Retained<UIViewController> {
    if let Some(existing) = crate::uikit::view_controller::owning_controller(view) {
        return existing;
    }
    // SAFETY: `initWithNibName:bundle:` is `UIViewController`'s designated initializer.
    let controller: Retained<UIViewController> = unsafe {
        msg_send![
            UIViewController::alloc(mtm),
            initWithNibName: Option::<&NSString>::None,
            bundle: Option::<&objc2_foundation::NSBundle>::None
        ]
    };
    controller.setView(Some(view));
    controller
}

/// Per-instance state for [`PagerView`].
pub struct PagerViewIvars {
    page_controller: Retained<UIPageViewController>,
    delegate: Retained<PagerDelegate>,
    indicator: Retained<UIPageControl>,
    views: RefCell<Vec<Retained<UIView>>>,
    current_page: Cell<usize>,
    show_page_indicator: Cell<bool>,
    on_select: RefCell<Option<SelectHandler>>,
}

impl fmt::Debug for PagerViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerViewIvars")
            .field("page_count", &self.views.borrow().len())
            .field("current_page", &self.current_page.get())
            .field("show_page_indicator", &self.show_page_indicator.get())
            .finish_non_exhaustive()
    }
}

define_class!(
    #[unsafe(super(UIView))]
    #[name = "CocoaUiPagerView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = PagerViewIvars]
    #[derive(Debug)]
    /// A `UIKit` horizontal paging container built on `UIPageViewController`
    /// and `UIPageControl`.
    pub struct PagerView;

    unsafe impl NSObjectProtocol for PagerView {}

    impl PagerView {
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            guarded("PagerView layoutSubviews", || {
                // SAFETY: `layoutSubviews` is a standard `UIView` method.
                let _: () = unsafe { msg_send![super(self), layoutSubviews] };
                let bounds = self.bounds();
                if let Some(page_view) = self.ivars().page_controller.view() {
                    page_view.setFrame(bounds);
                }
                let indicator = &self.ivars().indicator;
                let indicator_size = indicator.sizeThatFits(bounds.size);
                let width = indicator_size.width.min(bounds.size.width);
                let height = indicator_size.height.max(24.0);
                let x = (bounds.size.width - width) * 0.5;
                let y = (bounds.size.height - INDICATOR_BOTTOM_INSET - height).max(0.0);
                indicator.setFrame(CGRect::new(
                    CGPoint::new(x, y),
                    CGSize::new(width, height),
                ));
            });
        }

        #[unsafe(method(pageControlChanged:))]
        fn page_control_changed(&self, sender: &UIPageControl) {
            guarded("PagerView pageControlChanged:", || {
                let raw = sender.currentPage();
                if raw < 0 {
                    return;
                }
                let target = usize::try_from(raw).unwrap_or(0);
                let previous = self.ivars().current_page.get();
                self.show_page(target, true, target < previous);
                if target != previous {
                    let handler = self.ivars().on_select.borrow().clone();
                    if let Some(handler) = handler {
                        handler(target);
                    }
                }
            });
        }
    }
);

impl PagerView {
    /// Creates an empty horizontal `UIKit` pager view.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `options: None` is valid for `UIPageViewController` scroll style.
        let page_controller = unsafe {
            UIPageViewController::initWithTransitionStyle_navigationOrientation_options(
                UIPageViewController::alloc(mtm),
                UIPageViewControllerTransitionStyle::Scroll,
                UIPageViewControllerNavigationOrientation::Horizontal,
                None,
            )
        };
        let delegate = PagerDelegate::new(mtm);
        page_controller.setDataSource(Some(ProtocolObject::from_ref(&*delegate)));
        page_controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        let indicator = UIPageControl::initWithFrame(UIPageControl::alloc(mtm), CGRect::ZERO);
        indicator.setHidesForSinglePage(true);

        let this = Self::alloc(mtm).set_ivars(PagerViewIvars {
            page_controller: page_controller.clone(),
            delegate: delegate.clone(),
            indicator: indicator.clone(),
            views: RefCell::new(Vec::new()),
            current_page: Cell::new(0),
            show_page_indicator: Cell::new(true),
            on_select: RefCell::new(None),
        });
        // SAFETY: `initWithFrame:` is `UIView`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };

        if let Some(page_view) = page_controller.view() {
            this.addSubview(&page_view);
        }
        this.addSubview(&indicator);

        // SAFETY: `this` implements `pageControlChanged:` and retains `indicator`.
        unsafe {
            indicator.addTarget_action_forControlEvents(
                Some(
                    std::ptr::from_ref::<Self>(this.as_ref())
                        .cast::<AnyObject>()
                        .as_ref()
                        .unwrap_unchecked(),
                ),
                sel!(pageControlChanged:),
                UIControlEvents::ValueChanged,
            );
        }

        let weak_this = objc2::rc::Weak::from_retained(&this);
        *delegate.ivars().on_transition.borrow_mut() = Some(Rc::new(move |index| {
            if let Some(pager) = weak_this.load() {
                pager.ivars().current_page.set(index);
                pager.sync_indicator();
                let handler = pager.ivars().on_select.borrow().clone();
                if let Some(handler) = handler {
                    handler(index);
                }
            }
        }));
        this
    }

    /// Replaces the ordered list of page views and displays `selected_index`.
    pub fn set_pages(&self, views: &[Retained<UIView>], selected_index: usize) {
        let mtm = MainThreadMarker::from(self);
        let controllers: Vec<Retained<UIViewController>> = {
            let existing_views = self.ivars().views.borrow();
            let existing_vcs = self.ivars().delegate.ivars().controllers.borrow();
            views
                .iter()
                .map(|view| {
                    let ptr = Retained::as_ptr(view);
                    if let Some(pos) = existing_views
                        .iter()
                        .position(|old| Retained::as_ptr(old) == ptr)
                        && let Some(vc) = existing_vcs.get(pos)
                    {
                        vc.clone()
                    } else {
                        make_page_controller(mtm, view)
                    }
                })
                .collect()
        };
        *self.ivars().views.borrow_mut() = views.to_vec();
        *self.ivars().delegate.ivars().controllers.borrow_mut() = controllers;

        let clamped = selected_index.min(views.len().saturating_sub(1));
        self.show_page(clamped, false, false);
    }

    /// Displays the page at `index`, optionally animating the scroll transition.
    pub fn set_current_page(&self, index: usize, animated: bool) {
        let previous = self.ivars().current_page.get();
        self.show_page(index, animated, index < previous);
    }

    /// Controls whether `UIPageControl` is shown.
    pub fn set_show_page_indicator(&self, show: bool) {
        self.ivars().show_page_indicator.set(show);
        self.sync_indicator();
    }

    /// Registers a callback invoked when the user swipes or adjusts `UIPageControl`.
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
        self.ivars().views.borrow().len()
    }

    /// Returns the underlying `UIPageControl` as a `UIView`.
    #[must_use]
    pub fn indicator_view(&self) -> Retained<UIView> {
        Retained::into_super(Retained::into_super(self.ivars().indicator.clone()))
    }

    fn show_page(&self, index: usize, animated: bool, reverse: bool) {
        let count = self.page_count();
        if count == 0 {
            self.ivars().current_page.set(0);
            self.ivars()
                .page_controller
                .setViewControllers_direction_animated_completion(
                    None,
                    UIPageViewControllerNavigationDirection::Forward,
                    false,
                    None,
                );
            self.sync_indicator();
            return;
        }
        let clamped = index.min(count - 1);
        self.ivars().current_page.set(clamped);
        let controller = self.ivars().delegate.ivars().controllers.borrow()[clamped].clone();
        let direction = if reverse {
            UIPageViewControllerNavigationDirection::Reverse
        } else {
            UIPageViewControllerNavigationDirection::Forward
        };
        let array = NSArray::from_retained_slice(&[controller]);
        self.ivars()
            .page_controller
            .setViewControllers_direction_animated_completion(
                Some(&array),
                direction,
                animated,
                None,
            );
        self.sync_indicator();
    }

    fn sync_indicator(&self) {
        let count = self.page_count();
        let current = self.ivars().current_page.get().min(count.saturating_sub(1));
        let show = self.ivars().show_page_indicator.get();
        let indicator = &self.ivars().indicator;
        indicator.setNumberOfPages(NSInteger::try_from(count).unwrap_or(NSInteger::MAX));
        indicator.setCurrentPage(NSInteger::try_from(current).unwrap_or(0));
        indicator.setHidden(!show || count == 0);
    }
}
