//! The `UIKit` navigation stack: a `UINavigationController` of content
//! view controllers.
//!
//! The controller keeps a stack of pages. `push`/`pop` animate the
//! transition; `set_pages` rebuilds the stack when the path changes outside
//! a user gesture. Each page's content lives in a plain content controller
//! so `set_nav_page` can install per-page chrome — leading/trailing bar
//! items, title, subtitle — on its `UINavigationItem`. The back-swipe edge
//! gesture reports through `set_pop_handler`, and interactive-pop
//! completion/cancellation is reported with `pop_completed`, so the model
//! path and the visible stack never disagree.
//!
//! # Safety
//!
//! The `unsafe` here defines `UIViewController` and
//! `UINavigationController` subclasses — the controller is its own
//! `UINavigationControllerDelegate`, watching transitions — and calls
//! `objc2`/`UIKit` bindings marked unsafe because `UIKit` view-controller
//! APIs are main-thread only, which the `MainThreadOnly` thread kind and
//! [`MainThreadMarker`] constructor guarantee.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSObjectProtocol, NSString};
use objc2_ui_kit::{
    NSDirectionalRectEdge, NSForegroundColorAttributeName, UIBarButtonItem, UIBarButtonItemStyle,
    UIBarPosition, UIBarPositioning, UIBarPositioningDelegate, UIButton, UIColor, UIControl,
    UIGestureRecognizer, UIGestureRecognizerDelegate, UINavigationBar, UINavigationBarAppearance,
    UINavigationBarDelegate, UINavigationController, UINavigationControllerDelegate,
    UINavigationItem, UINavigationItemLargeTitleDisplayMode, UIScrollView, UISearchBar,
    UISearchBarDelegate, UISearchController, UISearchControllerDelegate, UISearchResultsUpdating,
    UITransitionContextFromViewControllerKey, UIView, UIViewController,
    UIViewControllerTransitionCoordinator, UIViewControllerTransitionCoordinatorContext,
};

use crate::callback::guarded;

/// `viewWillAppear:` listener, called with `UIKit`'s `animated` flag.
type WillAppearHandler = Rc<dyn Fn(bool)>;

/// Answers the page's top-edge scroll view for `contentScrollViewForEdge:`.
type ScrollSurfaceHandler = Rc<dyn Fn(&NavContentController) -> Option<Retained<UIScrollView>>>;

/// Called when the search controller presents or dismisses.
type SearchActiveHandler = Rc<dyn Fn(bool)>;

/// A plain content view controller, reporting when its view appears.
pub struct NavContentControllerIvars {
    /// Answers `contentScrollViewForEdge:` for the top edge.
    scroll_surface: RefCell<Option<ScrollSurfaceHandler>>,
    /// Called when the controller's view appears.
    appear: RefCell<Option<Rc<dyn Fn()>>>,
    /// Called when the controller's view is about to appear.
    will_appear: RefCell<Option<WillAppearHandler>>,
    /// Called when the controller's view disappears.
    disappear: RefCell<Option<Rc<dyn Fn()>>>,
    /// The search field's change sink, reporting the current text.
    search_change: RefCell<Option<SearchChangeHandler>>,
    /// The search field's submit sink, reporting when Search is tapped.
    search_submit: RefCell<Option<Rc<dyn Fn()>>>,
    /// The search controller's active-state sink, reporting presentation/dismissal.
    search_active_change: RefCell<Option<SearchActiveHandler>>,
    /// The page's `UISearchResultsUpdating`, retained for the weak outlet.
    search_updater: RefCell<Option<Retained<SearchUpdater>>>,
    /// The page's search drawer, retained for later updates.
    search_controller: RefCell<Option<Retained<UISearchController>>>,
    /// Whether the stack's toolbar should hide while this page is topmost.
    /// `set_page` runs before the page is pushed — `navigationController()`
    /// is nil then — so the intent is recorded here and the owning
    /// `NavigationController` applies it when the page resolves.
    toolbar_hidden: Cell<bool>,
    /// Whether the stack's navigation bar should hide while this page is
    /// topmost — recorded like `toolbar_hidden` and applied the same way.
    bar_hidden: Cell<bool>,
}

impl fmt::Debug for NavContentControllerIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavContentControllerIvars").finish()
    }
}

define_class!(
    // SAFETY: `UIViewController`'s designated initializer is
    // `initWithNibName:bundle:`; `NavContentController::new` passes nil/None,
    // and the class does not implement `Drop`.
    #[unsafe(super(UIViewController))]
    #[name = "CocoaUiNavContentController"]
    #[thread_kind = MainThreadOnly]
    #[ivars = NavContentControllerIvars]
    #[derive(Debug)]
    /// A `UIViewController` hosting one navigation page's content.
    pub struct NavContentController;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UIViewController`.
    unsafe impl NSObjectProtocol for NavContentController {}

    impl NavContentController {
        // SAFETY: overriding `viewWillAppear:` carries no obligations.
        #[unsafe(method(viewWillAppear:))]
        fn view_will_appear(&self, animated: bool) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), viewWillAppear: animated] };
            let handler = self.ivars().will_appear.borrow().clone();
            if let Some(handler) = handler {
                handler(animated);
            }
        }

        // SAFETY: overriding `viewDidAppear:` carries no obligations.
        #[unsafe(method(viewDidAppear:))]
        fn view_did_appear(&self, animated: bool) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), viewDidAppear: animated] };
            let handler = self.ivars().appear.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        }

        // SAFETY: `contentScrollViewForEdge:` is `UIViewController`'s
        // query for the scroll view that controls edge chrome. `UIKit`
        // asks it for the top edge to tie the navigation bar — large
        // title collapse, the search field's reveal — to the page's
        // list. Re-resolving on every query keeps the answer current as
        // the page's content changes; every other edge is `super`'s.
        #[unsafe(method_id(contentScrollViewForEdge:))]
        fn content_scroll_view_for_edge(
            &self,
            edge: NSDirectionalRectEdge,
        ) -> Option<Retained<UIScrollView>> {
            guarded("NavContentController contentScrollViewForEdge:", || {
                if edge.contains(NSDirectionalRectEdge::Top) {
                    let handler = self.ivars().scroll_surface.borrow().clone();
                    return handler.and_then(|handler| handler(self));
                }
                // SAFETY: forwards the same selector to `super`.
                unsafe { msg_send![super(self), contentScrollViewForEdge: edge] }
            })
        }

        // SAFETY: overriding `viewDidDisappear:` carries no obligations.
        #[unsafe(method(viewDidDisappear:))]
        fn view_did_disappear(&self, animated: bool) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), viewDidDisappear: animated] };
            let handler = self.ivars().disappear.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        }
    }
);

impl NavContentController {
    /// A controller hosting `view` — added as a subview covering the
    /// controller's view, laid out at `viewDidLayoutSubviews`.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, view: &objc2_ui_kit::UIView) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(NavContentControllerIvars {
            scroll_surface: RefCell::new(None),
            appear: RefCell::new(None),
            will_appear: RefCell::new(None),
            disappear: RefCell::new(None),
            search_change: RefCell::new(None),
            search_submit: RefCell::new(None),
            search_active_change: RefCell::new(None),
            search_updater: RefCell::new(None),
            search_controller: RefCell::new(None),
            toolbar_hidden: Cell::new(true),
            bar_hidden: Cell::new(false),
        });
        // SAFETY: `initWithNibName:bundle:` is `UIViewController`'s
        // designated initializer; nil names and bundles load nothing.
        let this: Retained<Self> = unsafe {
            msg_send![
                super(this),
                initWithNibName: Option::<&NSString>::None,
                bundle: Option::<&objc2_foundation::NSBundle>::None
            ]
        };
        // A nested `UINavigationController`'s view (a stack inside a page)
        // still needs the containment chain for its appearance callbacks;
        // capture the owner before `setView` installs `this` as the view's
        // responder delegate.
        let owner = crate::uikit::view_controller::owning_controller(view);
        this.setView(Some(view));
        if let Some(child) = owner
            && Retained::as_ptr(&child) != Retained::as_ptr(&this).cast()
        {
            crate::uikit::view_controller::add_child(&this, &child);
            crate::uikit::view_controller::did_move_to_parent(&child);
        }
        this
    }

    /// The scroll view controlling top-edge chrome — the navigation
    /// bar's tracking surface — answered whenever `UIKit` asks this
    /// controller's `contentScrollViewForEdge:`. The handler re-resolves
    /// the surface on each query.
    pub fn set_top_scroll_surface(
        &self,
        handler: impl Fn(&Self) -> Option<Retained<UIScrollView>> + 'static,
    ) {
        self.ivars().scroll_surface.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` each time the page's view appears.
    pub fn set_appear_handler(&self, handler: impl Fn() + 'static) {
        self.ivars().appear.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` each time the page's view is about to appear, with
    /// `UIKit`'s `animated` argument.
    pub fn set_will_appear_handler(&self, handler: impl Fn(bool) + 'static) {
        self.ivars().will_appear.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` each time the page's view disappears.
    pub fn set_disappear_handler(&self, handler: impl Fn() + 'static) {
        self.ivars().disappear.replace(Some(Rc::new(handler)));
    }

    /// Draws the page's title and large title in `color`, over the bar's
    /// default background.
    pub fn set_title_color(&self, color: &UIColor) {
        // SAFETY: `navigationItem` is a `UIViewController` getter on the
        // main thread; the returned item is owned by the controller.
        let item: Retained<UINavigationItem> = unsafe { msg_send![self, navigationItem] };
        TitleAppearances::new(self.mtm(), color, None).apply_to_item(&item);
    }

    /// The navigation item chrome this page installs.
    ///
    /// `UINavigationItem` is a property the controller itself owns, not part
    /// of the view hierarchy, so the page's chrome applies through it rather
    /// than through a subview.
    pub fn set_page(&self, page: &NavPage) {
        // SAFETY: `navigationItem` is a `UIViewController` getter on the
        // main thread; the returned item is owned by the controller.
        let item: Retained<UINavigationItem> = unsafe { msg_send![self, navigationItem] };
        item.setTitle(Some(&NSString::from_str(&page.title)));
        item.setTitleView(page.title_view.as_deref());
        item.setSubtitle(page.subtitle.as_deref().map(NSString::from_str).as_deref());
        let mtm = self.mtm();
        if page.leading.is_empty() {
            item.setLeftBarButtonItems(None);
        } else {
            item.setLeftBarButtonItems(Some(&NSArray::from_retained_slice(&page.leading)));
        }
        item.setLeftItemsSupplementBackButton(!page.leading.is_empty());
        if page.trailing.is_empty() {
            item.setRightBarButtonItems(None);
        } else {
            item.setRightBarButtonItems(Some(&NSArray::from_retained_slice(&page.trailing)));
        }
        item.setLargeTitleDisplayMode(page.large_title.native());
        // The page controls its own back affordance: a semantic back action,
        // or no back at all (a root page, or a page that declared none).
        item.setHidesBackButton(page.hides_back);
        if let Some(on_back) = &page.on_back {
            let on_back = on_back.clone();
            item.setBackAction(Some(&handler_action(mtm, move || on_back())));
        }
        if page.bottom.is_empty() {
            self.setToolbarItems(None);
        } else {
            self.setToolbarItems(Some(&NSArray::from_retained_slice(&page.bottom)));
        }
        self.ivars().toolbar_hidden.set(page.bottom.is_empty());
        self.ivars().bar_hidden.set(page.hidden);
        if let Some(nav) = self.topmost_navigation_controller() {
            nav.setToolbarHidden_animated(page.bottom.is_empty(), false);
            nav.setNavigationBarHidden_animated(page.hidden, false);
        }
        self.set_page_search(mtm, &item, page);
    }

    /// Updates only the bar's title view, leading/trailing bar items, and bottom
    /// toolbar items without disturbing search or back-action state.
    pub fn set_items(
        &self,
        title_view: Option<&UIView>,
        leading: &[Retained<UIBarButtonItem>],
        trailing: &[Retained<UIBarButtonItem>],
        bottom: &[Retained<UIBarButtonItem>],
    ) {
        // SAFETY: `navigationItem` is a `UIViewController` getter on the
        // main thread; the returned item is owned by the controller.
        let item: Retained<UINavigationItem> = unsafe { msg_send![self, navigationItem] };
        item.setTitleView(title_view);
        if leading.is_empty() {
            item.setLeftBarButtonItems(None);
        } else {
            item.setLeftBarButtonItems(Some(&NSArray::from_retained_slice(leading)));
        }
        item.setLeftItemsSupplementBackButton(!leading.is_empty());
        if trailing.is_empty() {
            item.setRightBarButtonItems(None);
        } else {
            item.setRightBarButtonItems(Some(&NSArray::from_retained_slice(trailing)));
        }
        if bottom.is_empty() {
            self.setToolbarItems(None);
        } else {
            self.setToolbarItems(Some(&NSArray::from_retained_slice(bottom)));
        }
        self.ivars().toolbar_hidden.set(bottom.is_empty());
        if let Some(nav) = self.topmost_navigation_controller() {
            nav.setToolbarHidden_animated(bottom.is_empty(), false);
        }
    }

    fn set_page_search(&self, mtm: MainThreadMarker, item: &UINavigationItem, page: &NavPage) {
        self.ivars().search_updater.replace(None);
        self.ivars().search_controller.replace(None);
        let Some(search) = &page.search else {
            item.setSearchController(None);
            return;
        };
        let results_controller: Option<Retained<UIViewController>> =
            search.results_view.as_ref().map(|results_view| {
                // SAFETY: `initWithNibName:bundle:` is `UIViewController`'s designated initializer.
                let vc: Retained<UIViewController> = unsafe {
                    msg_send![
                        mtm.alloc::<UIViewController>(),
                        initWithNibName: Option::<&NSString>::None,
                        bundle: Option::<&NSBundle>::None
                    ]
                };
                vc.setView(Some(results_view));
                vc
            });
        // SAFETY: `initWithSearchResultsController:` is
        // `UISearchController`'s designated initializer; a nil
        // results controller keeps the current content — a
        // results-less search controller draws over the page
        // itself.
        let controller: Retained<UISearchController> = unsafe {
            msg_send![
                mtm.alloc::<UISearchController>(),
                initWithSearchResultsController: results_controller.as_deref()
            ]
        };
        if search.results_view.is_some() {
            controller.setShowsSearchResultsController(true);
        }
        let bar = controller.searchBar();
        if let Some(placeholder) = search.placeholder.as_deref() {
            bar.setPlaceholder(Some(&NSString::from_str(placeholder)));
        } else {
            bar.setPlaceholder(None);
        }
        bar.setText(Some(&NSString::from_str(&search.text)));
        let updater = SearchUpdater::new(mtm);
        updater.set_change_handler({
            let this = Retained::<Self>::from(self);
            move |text| {
                if let Some(handler) = this.ivars().search_change.borrow().as_ref() {
                    handler(text);
                }
            }
        });
        updater.set_submit_handler({
            let this = Retained::<Self>::from(self);
            move || {
                if let Some(handler) = this.ivars().search_submit.borrow().as_ref() {
                    handler();
                }
            }
        });
        updater.set_active_change_handler({
            let this = Retained::<Self>::from(self);
            move |active| {
                if let Some(handler) = this.ivars().search_active_change.borrow().as_ref() {
                    handler(active);
                }
            }
        });
        controller.setSearchResultsUpdater(Some(ProtocolObject::from_ref(&*updater)));
        controller.setDelegate(Some(ProtocolObject::from_ref(&*updater)));
        bar.setDelegate(Some(ProtocolObject::from_ref(&*updater)));
        if let Some(placement) = search.placement {
            item.setPreferredSearchBarPlacement(placement.native());
        }
        if let Some(hides) = search.hides_when_scrolling {
            item.setHidesSearchBarWhenScrolling(hides);
        }
        item.setSearchController(Some(&controller));
        if search.active {
            controller.setActive(true);
        }
        // `searchResultsUpdater` and delegates are weak outlets — the
        // controller keeps the updater and drawer alive for the page's life.
        self.ivars().search_updater.replace(Some(updater));
        self.ivars().search_controller.replace(Some(controller));
        self.setDefinesPresentationContext(true);
    }

    /// The stack's navigation controller while this page is its top —
    /// the only state in which a page may write the shared bars. A page
    /// further down records its intent and applies it when it shows
    /// again.
    fn topmost_navigation_controller(&self) -> Option<Retained<UINavigationController>> {
        let nav = self.navigationController()?;
        nav.topViewController()
            .is_some_and(|top| core::ptr::eq(Retained::as_ptr(&top), &raw const **self))
            .then_some(nav)
    }

    /// Records `hidden` as this page's navigation-bar intent and, when
    /// the page is topmost, writes the stack's bar — the reactive
    /// counterpart of [`set_page`](Self::set_page)'s `NavPage::hidden`
    /// flag. A buried page's intent waits for the transition that shows
    /// it.
    pub fn set_bar_hidden(&self, hidden: bool, animated: bool) {
        self.ivars().bar_hidden.set(hidden);
        if let Some(nav) = self.topmost_navigation_controller() {
            nav.setNavigationBarHidden_animated(hidden, animated);
        }
    }

    /// Runs `handler` with the search field's current text on each edit.
    pub fn set_search_change_handler(&self, handler: impl Fn(String) + 'static) {
        self.ivars().search_change.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` when the user taps the search button.
    pub fn set_search_submit_handler(&self, handler: impl Fn() + 'static) {
        self.ivars().search_submit.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` when the search controller presents or dismisses.
    pub fn set_search_active_change_handler(&self, handler: impl Fn(bool) + 'static) {
        self.ivars()
            .search_active_change
            .replace(Some(Rc::new(handler)));
    }

    /// Presents or dismisses the page's search controller when attached.
    pub fn set_search_active(&self, active: bool) {
        if let Some(controller) = self.ivars().search_controller.borrow().as_ref()
            && controller.isActive() != active
        {
            controller.setActive(active);
        }
    }

    /// The current text of the page's search field, when it has one.
    ///
    /// Drives the binding→platform direction without going through the
    /// change handler.
    pub fn set_search_text(&self, text: &str) {
        // SAFETY: `navigationItem` is a `UIViewController` getter on the
        // main thread.
        let item: Retained<objc2_ui_kit::UINavigationItem> =
            unsafe { msg_send![self, navigationItem] };
        if let Some(controller) = item.searchController() {
            let bar = controller.searchBar();
            if bar.text().is_none_or(|current| current.to_string() != text) {
                bar.setText(Some(&NSString::from_str(text)));
            }
        }
    }

    /// The search drawer's placeholder, when one is attached.
    pub fn set_search_placeholder(&self, placeholder: Option<&str>) {
        // SAFETY: `navigationItem` is a `UIViewController` getter on the
        // main thread.
        let item: Retained<objc2_ui_kit::UINavigationItem> =
            unsafe { msg_send![self, navigationItem] };
        if let Some(controller) = item.searchController() {
            controller
                .searchBar()
                .setPlaceholder(placeholder.map(NSString::from_str).as_deref());
        }
    }
}

/// The text-change, submit, and active-state reporter a page's search drawer fires
/// through — `UISearchResultsUpdating`, `UISearchBarDelegate`, and
/// `UISearchControllerDelegate`.
pub struct SearchUpdaterIvars {
    /// Called with the search bar's current text when it changes.
    change: RefCell<Option<SearchChangeHandler>>,
    /// Called when the user submits the query via the keyboard Search button.
    submit: RefCell<Option<Rc<dyn Fn()>>>,
    /// Called when the search controller becomes active or inactive.
    active_change: RefCell<Option<SearchActiveHandler>>,
}

impl fmt::Debug for SearchUpdaterIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchUpdaterIvars").finish()
    }
}

define_class!(
    // SAFETY: `NSObject`'s `init` is its designated initializer; the class
    // does not implement `Drop`.
    #[unsafe(super(objc2::runtime::NSObject))]
    #[name = "CocoaUiSearchUpdater"]
    #[thread_kind = MainThreadOnly]
    #[ivars = SearchUpdaterIvars]
    #[derive(Debug)]
    /// Reports `UISearchController` text edits, submissions and presentation state.
    pub struct SearchUpdater;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSObject`.
    unsafe impl NSObjectProtocol for SearchUpdater {}

    // SAFETY: `updateSearchResultsForSearchController:` carries
    // `UISearchResultsUpdating`'s signature.
    unsafe impl UISearchResultsUpdating for SearchUpdater {
        #[unsafe(method(updateSearchResultsForSearchController:))]
        fn update_search_results_for_search_controller(
            &self,
            search_controller: &UISearchController,
        ) {
            guarded(
                "SearchUpdater updateSearchResultsForSearchController:",
                || {
                    let handler = self.ivars().change.borrow().clone();
                    if let Some(handler) = handler {
                        let text = search_controller
                            .searchBar()
                            .text()
                            .unwrap_or_default()
                            .to_string();
                        handler(text);
                    }
                },
            );
        }
    }

    // SAFETY: `SearchUpdater` exposes no optional `UIBarPositioningDelegate` methods.
    unsafe impl UIBarPositioningDelegate for SearchUpdater {}

    // SAFETY: `searchBarSearchButtonClicked:` carries `UISearchBarDelegate`'s signature.
    unsafe impl UISearchBarDelegate for SearchUpdater {
        #[unsafe(method(searchBarSearchButtonClicked:))]
        fn search_bar_search_button_clicked(&self, _search_bar: &UISearchBar) {
            guarded("SearchUpdater searchBarSearchButtonClicked:", || {
                let handler = self.ivars().submit.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
            });
        }
    }

    // SAFETY: `UISearchControllerDelegate` methods carry `UISearchControllerDelegate`'s signatures.
    unsafe impl UISearchControllerDelegate for SearchUpdater {
        #[unsafe(method(didPresentSearchController:))]
        fn did_present_search_controller(&self, _search_controller: &UISearchController) {
            guarded("SearchUpdater didPresentSearchController:", || {
                let handler = self.ivars().active_change.borrow().clone();
                if let Some(handler) = handler {
                    handler(true);
                }
            });
        }

        #[unsafe(method(didDismissSearchController:))]
        fn did_dismiss_search_controller(&self, _search_controller: &UISearchController) {
            guarded("SearchUpdater didDismissSearchController:", || {
                let handler = self.ivars().active_change.borrow().clone();
                if let Some(handler) = handler {
                    handler(false);
                }
            });
        }
    }
);

impl SearchUpdater {
    /// An updater with no handler yet.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SearchUpdaterIvars {
            change: RefCell::new(None),
            submit: RefCell::new(None),
            active_change: RefCell::new(None),
        });
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    /// Runs `handler` with the search field's current text on each edit.
    pub fn set_change_handler(&self, handler: impl Fn(String) + 'static) {
        self.ivars().change.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` when the user submits from the search keyboard button.
    pub fn set_submit_handler(&self, handler: impl Fn() + 'static) {
        self.ivars().submit.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` when the search controller presents or dismisses.
    pub fn set_active_change_handler(&self, handler: impl Fn(bool) + 'static) {
        self.ivars().active_change.replace(Some(Rc::new(handler)));
    }
}

/// How a page's title draws in the bar.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LargeTitle {
    /// The platform chooses — a large title at the stack's root under
    /// `prefersLargeTitles`, inline elsewhere.
    #[default]
    Automatic,
    /// Always inline.
    Inline,
    /// Always large.
    Large,
}

impl LargeTitle {
    const fn native(self) -> UINavigationItemLargeTitleDisplayMode {
        match self {
            Self::Automatic => UINavigationItemLargeTitleDisplayMode::Automatic,
            Self::Inline => UINavigationItemLargeTitleDisplayMode::Never,
            Self::Large => UINavigationItemLargeTitleDisplayMode::Always,
        }
    }
}

/// Where the navigation bar places the page's search field —
/// `UINavigationItemSearchBarPlacement`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SearchBarPlacement {
    /// The platform chooses — `.automatic`.
    #[default]
    Automatic,
    /// Stacked below the bar's other content — `.stacked`.
    Stacked,
}

impl SearchBarPlacement {
    const fn native(self) -> objc2_ui_kit::UINavigationItemSearchBarPlacement {
        match self {
            Self::Automatic => objc2_ui_kit::UINavigationItemSearchBarPlacement::Automatic,
            Self::Stacked => objc2_ui_kit::UINavigationItemSearchBarPlacement::Stacked,
        }
    }
}

/// A page's search drawer: the field's placeholder, its text at install
/// time, whether it starts active, optional suggestions view, and where the
/// field sits in the bar.
#[derive(Debug, Default)]
pub struct NavSearch {
    /// The optional placeholder text; `None` keeps the platform's default.
    pub placeholder: Option<String>,
    /// The text the field starts with — the binding's current value.
    pub text: String,
    /// Whether the search controller starts active.
    pub active: bool,
    /// Optional view rendered inside the search results controller while active.
    pub results_view: Option<Retained<objc2_ui_kit::UIView>>,
    /// The field's placement in the bar — `preferredSearchBarPlacement`.
    /// `None` leaves the platform default in place.
    pub placement: Option<SearchBarPlacement>,
    /// `hidesSearchBarWhenScrolling`: when true the bar's height tracks the
    /// offset of the page's top-edge scroll view
    /// (`contentScrollViewForEdge:`) — a bar `UIKit` never sees scroll
    /// begins at zero height. `None` leaves the platform default in place:
    /// the field tucked under the large title, revealed by pulling the
    /// content down.
    pub hides_when_scrolling: Option<bool>,
}

/// One page's navigation-bar chrome.
#[derive(Default)]
pub struct NavPage {
    /// The page's title.
    pub title: String,
    /// A view replacing the title text, or `None` for the plain title.
    pub title_view: Option<Retained<objc2_ui_kit::UIView>>,
    /// The page's subtitle, when its bar state declares one.
    pub subtitle: Option<String>,
    /// Leading bar items, left to right.
    pub leading: Vec<Retained<UIBarButtonItem>>,
    /// Trailing bar items, right to left.
    pub trailing: Vec<Retained<UIBarButtonItem>>,
    /// Bottom-bar items — the toolbar the page presents under its content.
    pub bottom: Vec<Retained<UIBarButtonItem>>,
    /// Whether the page hides the back button.
    pub hides_back: bool,
    /// The semantic back action the page's back affordance runs — `None`
    /// leaves the bar's default (root pages still hide it via
    /// `hides_back`).
    pub on_back: Option<Rc<dyn Fn()>>,
    /// The page's search drawer, when its bar state declares one.
    pub search: Option<NavSearch>,
    /// How the page's title displays.
    pub large_title: LargeTitle,
    /// Whether the navigation bar hides while this page is topmost.
    pub hidden: bool,
}

impl fmt::Debug for NavPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavPage")
            .field("title", &self.title)
            .field("title_view", &self.title_view)
            .field("subtitle", &self.subtitle)
            .field("leading", &self.leading)
            .field("trailing", &self.trailing)
            .field("bottom", &self.bottom)
            .field("hides_back", &self.hides_back)
            .field("has_back_action", &self.on_back.is_some())
            .field("search", &self.search)
            .field("large_title", &self.large_title)
            .field("hidden", &self.hidden)
            .finish()
    }
}

/// A bar button wrapping a hosted view — the `WaterUI` item model hands the
/// platform a view, not an icon-and-action pair, so chrome items are
/// `initWithCustomView:`.
///
/// The action the page's search drawer reports text changes through.
type SearchChangeHandler = Rc<dyn Fn(String)>;

/// The gate an interactive pop consults — the top page's pop verdict.
type PopGate = Rc<dyn Fn() -> bool>;

/// The transition-settled sink a navigation controller reports through.
type ShowHandler = Rc<dyn Fn(usize)>;

/// A bar button wrapping a hosted view — the `WaterUI` item model hands the
/// platform a view, not an icon-and-action pair, so chrome items are
/// `initWithCustomView:`.
pub struct BarButtonIvars {
    /// Called when the button is tapped.
    action: RefCell<Option<Rc<dyn Fn()>>>,
    /// The hosted view.
    hosted: Retained<objc2_ui_kit::UIView>,
    /// The hosted view's measured size: the frame its owner gave it before
    /// hosting, which the owner took from the content's own measure.
    content: CGSize,
}

impl fmt::Debug for BarButtonIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BarButtonIvars").finish()
    }
}

define_class!(
    // SAFETY: `UIControl`'s designated initializer is `initWithFrame:`,
    // which `BarButton::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(UIControl))]
    #[name = "CocoaUiBarButton"]
    #[thread_kind = MainThreadOnly]
    #[ivars = BarButtonIvars]
    #[derive(Debug)]
    /// A `UIControl` hosting a view for a bar button item.
    pub struct BarButton;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UIControl`.
    unsafe impl NSObjectProtocol for BarButton {}

    impl BarButton {
        // SAFETY: `tapped` is this class's own `.touchUpInside` action.
        #[unsafe(method(tapped))]
        fn tapped(&self) {
            let handler = self.ivars().action.borrow().clone();
            if let Some(handler) = handler {
                handler();
            }
        }

        // SAFETY: `intrinsicContentSize` carries `UIView`'s signature. The
        // bar sizes a custom view by this, so it reports the hosted
        // content's measured size.
        #[unsafe(method(intrinsicContentSize))]
        fn intrinsic_content_size(&self) -> CGSize {
            self.ivars().content
        }

        // SAFETY: `sizeThatFits:` carries `UIView`'s signature; the control
        // is exactly as large as its content whatever size is proposed.
        #[unsafe(method(sizeThatFits:))]
        fn size_that_fits(&self, _size: CGSize) -> CGSize {
            self.ivars().content
        }

        // SAFETY: `layoutSubviews` carries `UIView`'s signature. The bar may
        // give the control more room than its content (the glass platter),
        // so the content keeps its size, centred in the bounds.
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            // SAFETY: `super`'s `layoutSubviews` takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };
            let ivars = self.ivars();
            let bounds = self.bounds().size;
            ivars.hosted.setFrame(CGRect::new(
                CGPoint::new(
                    (bounds.width - ivars.content.width) / 2.0,
                    (bounds.height - ivars.content.height) / 2.0,
                ),
                ivars.content,
            ));
        }
    }
);

impl BarButton {
    /// A bar button hosting `view`.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, view: &objc2_ui_kit::UIView) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(BarButtonIvars {
            action: RefCell::new(None),
            hosted: view.retain(),
            content: view.frame().size,
        });
        // SAFETY: `initWithFrame:` is `UIControl`'s designated initializer;
        // the button is measured by its hosted view.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: view.frame()] };
        this.addSubview(view);
        // SAFETY: `self` is the target of `tapped`.
        unsafe {
            this.addTarget_action_forControlEvents(
                Some(
                    std::ptr::from_ref::<Self>(this.as_ref())
                        .cast::<AnyObject>()
                        .as_ref()
                        .unwrap_unchecked(),
                ),
                objc2::sel!(tapped),
                objc2_ui_kit::UIControlEvents::TouchUpInside,
            );
        }
        this
    }

    /// Runs `handler` when the button is tapped.
    pub fn set_action(&self, handler: impl Fn() + 'static) {
        self.ivars().action.replace(Some(Rc::new(handler)));
    }
}

/// A `UIBarButtonItem` from a symbol name and/or a hosted view.
#[must_use]
pub fn bar_item(
    mtm: MainThreadMarker,
    symbol: Option<&str>,
    view: Option<&objc2_ui_kit::UIView>,
    action: Option<Rc<dyn Fn()>>,
) -> Retained<UIBarButtonItem> {
    if let Some(view) = view {
        let button = BarButton::new(mtm, view);
        button.set_action(move || {
            if let Some(action) = action.as_ref() {
                action();
            }
        });
        return UIBarButtonItem::initWithCustomView(mtm.alloc(), &button);
    }
    let image = symbol
        .and_then(|symbol| objc2_ui_kit::UIImage::systemImageNamed(&NSString::from_str(symbol)));
    image_bar_item(mtm, image.as_deref(), action)
}

/// The three appearances (standard, compact, scroll-edge) that draw a
/// bar's title and large title in `title`.
///
/// With no `background` the bar keeps `UIKit`'s default material, and the
/// scroll-edge appearance keeps the transparent background `UIKit` gives a
/// large-title bar at the top of its content. With a `background` every
/// state draws that opaque colour, as a bar tint does.
struct TitleAppearances {
    standard: Retained<UINavigationBarAppearance>,
    compact: Retained<UINavigationBarAppearance>,
    scroll_edge: Retained<UINavigationBarAppearance>,
}

impl TitleAppearances {
    fn new(mtm: MainThreadMarker, title: &UIColor, background: Option<&UIColor>) -> Self {
        let appearance = |transparent: bool| {
            let appearance = UINavigationBarAppearance::new(mtm);
            match background {
                Some(background) => {
                    appearance.configureWithOpaqueBackground();
                    appearance.setBackgroundColor(Some(background));
                }
                None if transparent => appearance.configureWithTransparentBackground(),
                None => appearance.configureWithDefaultBackground(),
            }
            // SAFETY: `NSForegroundColorAttributeName` is an exported
            // `NSAttributedStringKey` and its value is a `UIColor`, the
            // attribute's documented type.
            let attributes: Retained<NSDictionary<NSString, AnyObject>> = unsafe {
                NSDictionary::from_slices(&[NSForegroundColorAttributeName], &[title.as_ref()])
            };
            // SAFETY: the dictionary maps the foreground-colour attribute
            // to a colour, a valid text attribute set for both titles.
            unsafe {
                appearance.setTitleTextAttributes(&attributes);
                appearance.setLargeTitleTextAttributes(&attributes);
            }
            appearance
        };
        Self {
            standard: appearance(false),
            compact: appearance(false),
            scroll_edge: appearance(true),
        }
    }

    fn apply_to_item(&self, item: &UINavigationItem) {
        item.setStandardAppearance(Some(&self.standard));
        item.setCompactAppearance(Some(&self.compact));
        item.setScrollEdgeAppearance(Some(&self.scroll_edge));
    }

    fn apply_to_bar(&self, bar: &UINavigationBar) {
        bar.setStandardAppearance(&self.standard);
        bar.setCompactAppearance(Some(&self.compact));
        bar.setScrollEdgeAppearance(Some(&self.scroll_edge));
    }
}

/// A standalone `UINavigationBar` — the in-content bar
/// when no `UINavigationController` hosts the page.
pub struct NavBarIvars {
    /// The one item the bar shows.
    item: Retained<UINavigationItem>,
    /// The colour of the title and large title, once the page sets one.
    title_color: RefCell<Option<Retained<UIColor>>>,
    /// The bar's background colour, when the page sets one.
    bar_color: RefCell<Option<Retained<UIColor>>>,
}

impl fmt::Debug for NavBarIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavBarIvars").finish()
    }
}

define_class!(
    // SAFETY: `UINavigationBar` initializes through `init`, which
    // `NavBar::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(UINavigationBar))]
    #[name = "CocoaUiNavBar"]
    #[thread_kind = MainThreadOnly]
    #[ivars = NavBarIvars]
    #[derive(Debug)]
    /// An in-content navigation bar presenting one page's chrome.
    pub struct NavBar;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UINavigationBar`.
    unsafe impl NSObjectProtocol for NavBar {}

    // SAFETY: `positionForBar:` carries `UIBarPositioningDelegate`'s
    // signature. The in-content bar docks clear of the status-bar band
    // while `TopAttached` extends its background upward to cover it —
    // §7.1's chrome split for a bar the host itself does not size.
    unsafe impl UIBarPositioningDelegate for NavBar {
        // SAFETY: see the module safety note.
        #[unsafe(method(positionForBar:))]
        fn position_for_bar(&self, _bar: &ProtocolObject<dyn UIBarPositioning>) -> UIBarPosition {
            UIBarPosition::TopAttached
        }
    }

    // SAFETY: `UINavigationBarDelegate` asks nothing of a `UINavigationBar`
    // beyond the `UIBarPositioningDelegate` above.
    unsafe impl UINavigationBarDelegate for NavBar {}
);

impl NavBar {
    /// A bar with one empty item.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `UINavigationItem` initializes through `init`.
        let item: Retained<UINavigationItem> =
            unsafe { msg_send![mtm.alloc::<UINavigationItem>(), init] };
        let this = Self::alloc(mtm).set_ivars(NavBarIvars {
            item,
            title_color: RefCell::new(None),
            bar_color: RefCell::new(None),
        });
        // SAFETY: `init` is `UIView`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        let items = NSArray::from_retained_slice(&[this.ivars().item.clone()]);
        this.setItems(Some(&items));
        // The bar answers `positionForBar:` as its own delegate — an
        // assign reference — so its background extends upward over the
        // status-bar band.
        this.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        this
    }

    /// Draws the title and large title in `color`, keeping the bar colour.
    pub fn set_title_color(&self, color: &UIColor) {
        self.ivars().title_color.replace(Some(color.retain()));
        self.refresh_appearance();
    }

    /// Fills the bar with `color`.
    pub fn set_bar_color(&self, color: &UIColor) {
        self.setBarTintColor(Some(color));
        self.ivars().bar_color.replace(Some(color.retain()));
        self.refresh_appearance();
    }

    /// Installs the appearances for the title and bar colours set so far.
    fn refresh_appearance(&self) {
        let ivars = self.ivars();
        let Some(title) = ivars.title_color.borrow().clone() else {
            return;
        };
        let background = ivars.bar_color.borrow().clone();
        TitleAppearances::new(self.mtm(), &title, background.as_deref()).apply_to_bar(self);
    }

    /// Applies a page's chrome to the bar's item — the subset of
    /// [`NavContentController::set_page`] an in-content bar draws:
    /// title, title view, leading/trailing items and the back affordance.
    pub fn set_page(&self, page: &NavPage) {
        let item = &*self.ivars().item;
        item.setTitle(Some(&NSString::from_str(&page.title)));
        item.setTitleView(page.title_view.as_deref());
        item.setSubtitle(page.subtitle.as_deref().map(NSString::from_str).as_deref());
        if page.leading.is_empty() {
            item.setLeftBarButtonItems(None);
        } else {
            item.setLeftBarButtonItems(Some(&NSArray::from_retained_slice(&page.leading)));
        }
        item.setLeftItemsSupplementBackButton(false);
        if page.trailing.is_empty() {
            item.setRightBarButtonItems(None);
        } else {
            item.setRightBarButtonItems(Some(&NSArray::from_retained_slice(&page.trailing)));
        }
        item.setHidesBackButton(page.hides_back);
        if let Some(on_back) = &page.on_back {
            let on_back = on_back.clone();
            item.setBackAction(Some(&handler_action(self.mtm(), move || on_back())));
        }
    }

    /// Updates only the bar's title view and leading/trailing bar items.
    pub fn set_items(
        &self,
        title_view: Option<&UIView>,
        leading: &[Retained<UIBarButtonItem>],
        trailing: &[Retained<UIBarButtonItem>],
    ) {
        let item = &*self.ivars().item;
        item.setTitleView(title_view);
        if leading.is_empty() {
            item.setLeftBarButtonItems(None);
        } else {
            item.setLeftBarButtonItems(Some(&NSArray::from_retained_slice(leading)));
        }
        item.setLeftItemsSupplementBackButton(false);
        if trailing.is_empty() {
            item.setRightBarButtonItems(None);
        } else {
            item.setRightBarButtonItems(Some(&NSArray::from_retained_slice(trailing)));
        }
    }
}

/// Applies `controller`'s recorded bar intents to `nav` — the page
/// records them in `set_page`, possibly before the stack owned it. A
/// controller the stack does not own gets the defaults: toolbar hidden,
/// navigation bar shown.
fn apply_bar_intent(nav: &NavigationController, controller: &UIViewController, animated: bool) {
    let (toolbar_hides, bar_hides) =
        controller
            .downcast_ref::<NavContentController>()
            .map_or((true, false), |page| {
                (
                    page.ivars().toolbar_hidden.get(),
                    page.ivars().bar_hidden.get(),
                )
            });
    nav.setToolbarHidden_animated(toolbar_hides, animated);
    nav.setNavigationBarHidden_animated(bar_hides, animated);
}

/// The navigation stack's model: the pages and the current pop state.
/// Called when the user pops one or more pages by gesture or back button:
/// the count of pages to drop.
type PopHandler = Rc<dyn Fn(usize)>;

/// The first `UIControl` in `view`'s subtree, depth-first — the control a
/// chrome item forwards its activation to, as `firstButton` did for the
/// `WaterUI` bar item's action.
#[must_use]
pub fn first_control(view: &objc2_ui_kit::UIView) -> Option<Retained<UIControl>> {
    if let Some(control) = view.downcast_ref::<UIControl>() {
        return Some(Retained::from(control));
    }
    for subview in &view.subviews() {
        if let Some(control) = first_control(&subview) {
            return Some(control);
        }
    }
    None
}

/// The first `UIButton` in `view`'s subtree, depth-first.
#[must_use]
pub fn first_button(view: &objc2_ui_kit::UIView) -> Option<Retained<UIButton>> {
    if let Some(button) = view.downcast_ref::<UIButton>() {
        return Some(Retained::from(button));
    }
    for subview in &view.subviews() {
        if let Some(button) = first_button(&subview) {
            return Some(button);
        }
    }
    None
}

/// Mirrors `button`'s enabled state onto `item`.
///
/// Seeds `isEnabled` from the button's current value, then keeps the item
/// in step through the button's enabled handler. The handler holds the
/// item weakly — the item's action already retains the button, so a
/// strong hold back would cycle.
///
/// A `button` that is not a [`CocoaUiButton`] breaks the contract: every
/// `UIButton` this crate constructs is the subclass. It is reported and the
/// item is not kept in step with later changes of the button's enabled state.
///
/// [`CocoaUiButton`]: crate::uikit::button::CocoaUiButton
pub fn mirror_enabled(button: &UIButton, item: &UIBarButtonItem) {
    item.setEnabled(button.isEnabled());
    let Some(button) = button.downcast_ref::<crate::uikit::button::CocoaUiButton>() else {
        waterui_contract::contract_violation!(
            "{button:?} is not a `CocoaUiButton`; the item does not follow later enabled changes"
        );
        return;
    };
    let weak = Weak::new(item);
    button.set_enabled_handler(move |enabled| {
        let Some(item) = weak.load() else {
            return;
        };
        item.setEnabled(enabled);
    });
}

/// A `UIBarButtonItem` drawing `image` inside the bar's chrome — the symbol
/// and view-rendered icons alike; `action` fires on tap.
#[must_use]
pub fn image_bar_item(
    mtm: MainThreadMarker,
    image: Option<&objc2_ui_kit::UIImage>,
    action: Option<Rc<dyn Fn()>>,
) -> Retained<UIBarButtonItem> {
    // SAFETY: `initWithImage:style:target:action:` is a `UIBarButtonItem`
    // designated initializer; nil target/action are valid.
    let item = unsafe {
        UIBarButtonItem::initWithImage_style_target_action(
            mtm.alloc(),
            image,
            UIBarButtonItemStyle::Plain,
            None,
            None,
        )
    };
    if let Some(action) = action {
        item.setPrimaryAction(Some(&handler_action(mtm, move || action())));
    }
    item
}

/// A `UIBarButtonItem` whose title the bar draws itself.
///
/// A text toolbar button goes through here. Hosting the rendered button
/// would hand the bar a `UIButton` whose configuration carries no title,
/// and the bar draws that as an empty capsule.
#[must_use]
pub fn title_bar_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Rc<dyn Fn()>>,
) -> Retained<UIBarButtonItem> {
    // SAFETY: `initWithTitle:style:target:action:` is a `UIBarButtonItem`
    // designated initializer; nil target/action are valid.
    let item = unsafe {
        UIBarButtonItem::initWithTitle_style_target_action(
            mtm.alloc(),
            Some(&NSString::from_str(title)),
            UIBarButtonItemStyle::Plain,
            None,
            None,
        )
    };
    if let Some(action) = action {
        item.setPrimaryAction(Some(&handler_action(mtm, move || action())));
    }
    item
}

/// A `UIAction` that runs `handler`.
fn handler_action(
    mtm: MainThreadMarker,
    handler: impl Fn() + 'static,
) -> Retained<objc2_ui_kit::UIAction> {
    let block = RcBlock::new(move |_: core::ptr::NonNull<objc2_ui_kit::UIAction>| handler());
    // SAFETY: `actionWithHandler:` copies the block, and the copy owns
    // `handler` for the action's life; `block` is released on return.
    unsafe { objc2_ui_kit::UIAction::actionWithHandler(RcBlock::as_ptr(&block), mtm) }
}

/// The navigation stack's model: the pages and the current pop state.
pub struct NavigationControllerIvars {
    /// Called when the user pops one or more pages by gesture or back
    /// button: the count of pages to drop.
    pop: RefCell<Option<PopHandler>>,
    /// Whether a user-driven pop may begin — the top page's
    /// `pop_enabled`/`pop_attempted` gate `gestureRecognizerShouldBegin`
    /// applies.
    pop_gate: RefCell<Option<PopGate>>,
    /// Called when a transition settles: the depth now visible. Model-driven
    /// transactions complete here — `transition_completed` on the `WaterUI`
    /// side — so the model only observes a pop once the stack matches.
    show: RefCell<Option<ShowHandler>>,
    /// The pages the model asked to show — a user-driven pop is reported
    /// only when the visible stack still matches it.
    expected_depth: Cell<usize>,
}

impl fmt::Debug for NavigationControllerIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavigationControllerIvars")
            .field("has_pop", &self.pop.borrow().is_some())
            .field("has_pop_gate", &self.pop_gate.borrow().is_some())
            .field("has_show", &self.show.borrow().is_some())
            .field("expected_depth", &self.expected_depth.get())
            .finish()
    }
}

define_class!(
    // SAFETY: `UINavigationController`'s designated initializer is
    // `initWithNibName:bundle:`; `NavigationController::new` passes nil/None,
    // and the class does not implement `Drop`.
    #[unsafe(super(UINavigationController))]
    #[name = "CocoaUiNavigationController"]
    #[thread_kind = MainThreadOnly]
    #[ivars = NavigationControllerIvars]
    #[derive(Debug)]
    /// A `UINavigationController` reporting user-driven pops.
    pub struct NavigationController;

    // SAFETY: `NSObjectProtocol` asks nothing of a `UINavigationController`.
    unsafe impl NSObjectProtocol for NavigationController {}

    // SAFETY: `gestureRecognizerShouldBegin:` carries
    // `UIGestureRecognizerDelegate`'s signature.
    unsafe impl UIGestureRecognizerDelegate for NavigationController {
        #[unsafe(method(gestureRecognizerShouldBegin:))]
        fn gesture_recognizer_should_begin(
            &self,
            gesture_recognizer: &UIGestureRecognizer,
        ) -> bool {
            let is_pop = self
                .interactivePopGestureRecognizer()
                .is_some_and(|pop| *pop == *gesture_recognizer);
            if is_pop && self.viewControllers().count() > 1 {
                self.ivars()
                    .pop_gate
                    .borrow()
                    .as_ref()
                    .is_none_or(|gate| gate())
            } else {
                !is_pop
            }
        }
    }

    // SAFETY: `navigationController:willShowViewController:animated:` and
    // `navigationController:didShowViewController:animated:` carry
    // `UINavigationControllerDelegate`'s signatures.
    unsafe impl UINavigationControllerDelegate for NavigationController {
        // SAFETY: see the module safety note. The incoming page's bar
        // intent applies as the page starts showing — before the
        // transition — so each bar's hide or show rides the same
        // animation.
        #[unsafe(method(navigationController:willShowViewController:animated:))]
        fn navigation_controller_will_show_view_controller_animated(
            &self,
            _navigation_controller: &UINavigationController,
            view_controller: &UIViewController,
            animated: bool,
        ) {
            apply_bar_intent(self, view_controller, animated);
            // A cancelled interactive transition leaves the incoming
            // page's intent applied while the outgoing page stays
            // topmost — when the coordinator reports the cancellation,
            // re-apply the staying page's intent.
            if let Some(coordinator) = self.transitionCoordinator()
                && coordinator.isInteractive()
            {
                let nav = self.retain();
                let block = RcBlock::new(
                    move |context: core::ptr::NonNull<
                        ProtocolObject<dyn UIViewControllerTransitionCoordinatorContext>,
                    >| {
                        // SAFETY: the transition context outlives the call.
                        let context = unsafe { context.as_ref() };
                        // SAFETY: `UIKit` exports the key as a constant
                        // for the process's lifetime.
                        let staying_key = unsafe { UITransitionContextFromViewControllerKey };
                        if context.isCancelled()
                            && let Some(staying) = context.viewControllerForKey(staying_key)
                        {
                            apply_bar_intent(&nav, &staying, false);
                        }
                    },
                );
                coordinator.notifyWhenInteractionChangesUsingBlock(&block);
            }
        }

        // SAFETY: see the module safety note.
        #[unsafe(method(navigationController:didShowViewController:animated:))]
        fn navigation_controller_did_show_view_controller_animated(
            &self,
            _navigation_controller: &UINavigationController,
            _view_controller: &UIViewController,
            _animated: bool,
        ) {
            let depth = self.viewControllers().count();
            let expected = self.ivars().expected_depth.replace(depth);
            if let Some(show) = self.ivars().show.borrow().as_ref() {
                show(depth);
            }
            if depth < expected {
                let handler = self.ivars().pop.borrow().clone();
                if let Some(handler) = handler {
                    handler(expected - depth);
                }
            }
        }
    }
);

impl NavigationController {
    /// A navigation stack with a single root page.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, root: &NavContentController) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(NavigationControllerIvars {
            pop: RefCell::new(None),
            pop_gate: RefCell::new(None),
            show: RefCell::new(None),
            expected_depth: Cell::new(1),
        });
        // SAFETY: `initWithRootViewController:` is a `UINavigationController`
        // initializer on an allocated instance.
        let this: Retained<Self> =
            unsafe { msg_send![super(this), initWithRootViewController: root] };
        // SAFETY: the controller conforms to `UINavigationControllerDelegate`;
        // the delegate is an assign reference.
        unsafe { this.setDelegate(Some(ProtocolObject::from_ref(&*this))) };
        // The edge-swipe gesture asks the delegate whether a pop may begin —
        // the top page's pop gate — and the controller answers as its own
        // `UIGestureRecognizerDelegate`.
        if let Some(gesture) = this.interactivePopGestureRecognizer() {
            gesture.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        }
        // The root page's intent was recorded before the stack owned it.
        apply_bar_intent(&this, root, false);
        this
    }

    /// Whether a user-initiated pop may begin: `handler` reports the top
    /// page's verdict at gesture start.
    pub fn set_pop_gate(&self, gate: impl Fn() -> bool + 'static) {
        self.ivars().pop_gate.replace(Some(Rc::new(gate)));
    }

    /// Runs `handler` with the visible depth each time a transition
    /// settles — model and native pops alike.
    pub fn set_show_handler(&self, handler: impl Fn(usize) + 'static) {
        self.ivars().show.replace(Some(Rc::new(handler)));
    }

    /// `navigationBar.prefersLargeTitles`: the gate each page's
    /// `largeTitleDisplayMode` consults — without it the per-item mode is
    /// inert and every title draws inline.
    pub fn set_prefers_large_titles(&self, prefers: bool) {
        self.navigationBar().setPrefersLargeTitles(prefers);
    }

    /// Inserts `child` into the controller's view above its pages and
    /// beneath the navigation bar and toolbar.
    ///
    /// # Panics
    ///
    /// Never: `UIViewController.view` loads the view on access.
    pub fn insert_beneath_bars(&self, child: &objc2_ui_kit::UIView) {
        let view = self
            .view()
            .expect("`UIViewController.view` loads the view on access, so it answers one");
        view.insertSubview_belowSubview(child, &self.navigationBar());
    }

    /// The pages currently on the stack, root first.
    #[must_use]
    pub fn pages(&self) -> Vec<Retained<NavContentController>> {
        self.viewControllers()
            .iter()
            .filter_map(|controller| controller.downcast::<NavContentController>().ok())
            .collect()
    }

    /// Replaces the pages below the topmost with `under` — the model's
    /// retained prefix — and pushes `new_pages` for `apply(inserted)`. The
    /// caller passes the stack it computed from the transaction.
    pub fn set_pages(&self, pages: &[Retained<NavContentController>], animated: bool) {
        self.ivars().expected_depth.set(pages.len());
        self.setViewControllers_animated(
            &objc2_foundation::NSArray::from_retained_slice(
                &pages
                    .iter()
                    .map(|p| p.clone().into_super())
                    .collect::<Vec<_>>(),
            ),
            animated,
        );
    }

    /// Pops `count` pages, animating the transition; reports `true` when
    /// the visible stack changed.
    pub fn pop_pages(&self, count: usize, animated: bool) -> bool {
        let depth = self.viewControllers().count();
        let Some(_nonempty) = depth.checked_sub(count + 1) else {
            return false;
        };
        let remaining = depth - count;
        let controllers = self.viewControllers();
        let Some(target) = controllers.iter().nth(remaining - 1) else {
            return false;
        };
        // SAFETY: `popToViewController:animated:` is a main-thread stack
        // update on a live navigation controller.
        let _: () = unsafe { msg_send![self, popToViewController: &*target, animated: animated] };
        true
    }

    /// Runs `handler` with the count of pages to drop when the user pops.
    pub fn set_pop_handler(&self, handler: impl Fn(usize) + 'static) {
        self.ivars().pop.replace(Some(Rc::new(handler)));
    }
}

/// The item's accessibility label — `UIBarItem`'s informal conformance has
/// no generated binding.
pub fn bar_item_accessibility_label(item: &UIBarButtonItem, label: &str) {
    let label = NSString::from_str(label);
    // SAFETY: `UIBarItem` conforms to `UIAccessibilityIdentification`; the
    // selector is declared on it.
    let _: () = unsafe { msg_send![item, setAccessibilityLabel: &*label] };
}
