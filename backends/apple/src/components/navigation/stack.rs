//! `Native<NavigationStack<(),()>>` — the navigation stack.
//!
//! One driver owns the model side (`NavigationController` transactions,
//! `NavigationDestinationState` callbacks); each platform projects pages
//! into its native container — `UINavigationController` on `UIKit`, a view
//! stack plus the window's toolbar coordinator on `AppKit`. Transactions
//! replace a suffix of the page list; user pops (interactive gesture, back
//! button) complete against the model through `popped()` +
//! `complete_native_pop`.
//!
//! `UIKit`: each page is a `NavContentController` holding the rendered
//! content; `set_page` applies the `Bar` chrome to `UINavigationItem` —
//! the chrome `WuiNavigationStack` configured in `viewWillAppear`.
//! `AppKit`: each page is an `NSView`; the bar chrome publishes into the
//! window's toolbar while the window carries a titlebar — the
//! `WuiWindowToolbar.attached(to:)` + `topEntry` wiring.

use alloc::boxed::Box;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;

use cocoa_ui::{Retained, view};
#[cfg(target_os = "ios")]
use waterui_backend_core::navigation::ResolvedNavigationView;
use waterui_backend_core::navigation::{
    AnyNavigationTransition, CustomNavigationController, NativeNavigationTransition,
    NavigationController, NavigationStackLayout, NavigationTransaction,
};
use waterui_core::{Environment, State};

use super::Fill;
use crate::contract::{Held, NativeLeaf, RenderContext};
use crate::transition::ghost::Ghost;
use crate::transition::live::{LiveChild, Removal};

/// The navigation stack realization.
pub fn realize_navigation_stack(
    value: NavigationStackLayout<Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    stack_leaf(value, ctx)
}

/// The stack's leaf: a `NavigationController` is inserted into the child
/// environment so `NavigationLink`/path bindings reach this driver, the
/// deferred root resolves against that environment, and the platform
/// driver is retained by the leaf's keep-alive.
fn stack_leaf(stack: NavigationStackLayout<Held>, ctx: &RenderContext<'_>) -> NativeLeaf {
    let driver = Rc::new(platform::Stack::new(stack.transition_style().clone()));
    let erased: Rc<dyn Sink> = driver.clone();
    let mut env = ctx.env().clone();
    let controller = NavigationController::new(Receiver {
        driver: Rc::downgrade(&erased),
    });
    env.insert(State(controller));
    driver.prepare(ctx, env.clone());
    let root = stack.resolve(&env);
    let mut leaf = driver.build(root);
    leaf.keep(driver);
    leaf
}

/// The split-column leaf: `content` renders as the root page of a fresh
/// [`platform::Stack`], and the returned `UINavigationController` is the
/// column's `viewController`. A collapsed split then pushes the page onto
/// the compact stack with the platform's back affordance, and the page's
/// `navigationItem` chrome — large title, the `searchable` field,
/// toolbar items — applies instead of drawing in-content.
#[cfg(target_os = "ios")]
pub(super) fn column_leaf(
    root: ResolvedNavigationView<Held>,
    ctx: &RenderContext<'_>,
) -> (
    NativeLeaf,
    cocoa_ui::Retained<cocoa_ui::uikit::NavigationController>,
) {
    let driver = Rc::new(platform::Stack::for_column());
    let erased: Rc<dyn Sink> = driver.clone();
    let mut env = ctx.env().clone();
    let controller = NavigationController::new(Receiver {
        driver: Rc::downgrade(&erased),
    });
    env.insert(State(controller));
    driver.prepare(ctx, env);
    let mut leaf = driver.build(root);
    let nav = driver.nav();
    leaf.keep(driver);
    (leaf, nav)
}

/// What each platform driver answers to transactions.
pub(super) trait Sink {
    /// Applies one suffix-replacing transaction.
    fn apply(&self, transaction: NavigationTransaction<Held>);
}

/// The controller side of the model-to-native handoff: transactions land
/// here from `NavigationController` and forward into the driver while it
/// lives.
#[derive(Debug)]
struct Receiver {
    /// The owning driver; transactions die with it.
    driver: Weak<dyn Sink>,
}

impl CustomNavigationController for Receiver {
    type Slot = Held;

    fn apply(&mut self, transaction: NavigationTransaction<Held>) {
        if let Some(driver) = self.driver.upgrade() {
            driver.apply(transaction);
        }
    }
}

/// The resolved transition kind for one page: the page's declared
/// transition, falling back to the stack's.
fn page_transition(
    declared: Option<&AnyNavigationTransition>,
    stack: &AnyNavigationTransition,
) -> NativeNavigationTransition {
    declared.unwrap_or(stack).native()
}

/// How an entry's `LiveChild` mounts: the initial build and pages
/// landing under the top mount plainly; the page a transaction pushes
/// on top plays its declared insertion (§5.5).
#[derive(Clone, Copy)]
enum Mount {
    /// The first page — nothing plays on initial build.
    Root,
    /// The transaction's new top page.
    Top,
    /// A page landing under the top — not visible, plays nothing.
    Below,
}

/// Removal ghosts of claimed pages a pop replaced, held until each
/// completes.
type Ghosts = Rc<RefCell<Vec<Ghost>>>;

/// Whether an entry's live child carries a `.transition(...)` claim.
fn is_claimed(leaf: &RefCell<Option<LiveChild>>) -> bool {
    leaf.borrow()
        .as_ref()
        .is_some_and(|leaf| leaf.claim().is_some())
}

/// Retires a leaving claimed page into a removal ghost `ghosts` holds
/// until it completes (§5.5). The caller has already moved the still-live
/// transition host to where the ghost plays: a ghost reparented after
/// `remove` sees a transient window loss, which it reads as completion.
fn retire_page(leaf: LiveChild, env: &Environment, ghosts: &Ghosts) {
    let ghost_view = view::retain_base(leaf.view());
    let held = Rc::downgrade(ghosts);
    let removal = Removal {
        env,
        slot: None,
        on_complete: Box::new(move || {
            if let Some(held) = held.upgrade() {
                held.borrow_mut().retain(|ghost| {
                    core::ptr::from_ref(ghost.host()) != Retained::as_ptr(&ghost_view)
                });
            }
        }),
    };
    if let Some(ghost) = leaf.remove(removal) {
        ghosts.borrow_mut().push(ghost);
    }
}

#[cfg(target_os = "ios")]
mod platform {
    use alloc::rc::Rc;
    use alloc::string::ToString;
    use alloc::vec::Vec;
    use core::cell::{OnceCell, RefCell};
    use core::fmt;

    use cocoa_ui::MainThreadMarker;
    use cocoa_ui::Retained;
    use cocoa_ui::geometry::Rect as KitRect;
    use cocoa_ui::objc2::MainThreadOnly as _;
    use cocoa_ui::objc2_ui_kit::UIBarButtonItem;
    use cocoa_ui::uikit::{
        HostView, LargeTitle, NavContentController, NavPage, NavSearch, bar_item,
    };
    use cocoa_ui::view;
    use nami::Signal;
    use waterui_backend_core::navigation::{
        AnyNavigationTransition, NativeNavigationTransition, NavigationController,
        NavigationDestinationState, NavigationSearch, NavigationTitleDisplayMode,
        NavigationTransaction, NavigationTransactionId, ResolvedNavigationView, SlotBuilder,
    };
    use waterui_controls::theme::color::Foreground;
    use waterui_core::Environment;
    use waterui_core::Str;
    use waterui_core::resolve::Resolvable;

    use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext, Renderer};
    use crate::theme::platform_color;
    use crate::transition::live::LiveChild;

    use super::super::bar::{
        BarItem, BarState, bar_item_frame, ios_suggestions_controller, search_prompt,
    };
    use super::{Fill, Ghosts, Mount, Sink, is_claimed, page_transition, retire_page};

    /// A pending transaction: it completes when `UINavigationController`
    /// settles to the expected depth — `didShow` reconciles the way the
    /// baseline's `expectedNativeStack` comparison did.
    struct Pending {
        /// The transaction's identifier.
        id: NavigationTransactionId,
        /// The depth that settles it.
        expected: usize,
        /// The states it removed — `popped` when it completes.
        removed: Vec<(Rc<RefCell<NavigationDestinationState>>, Environment)>,
    }

    impl fmt::Debug for Pending {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Pending")
                .field("id", &self.id)
                .field("expected", &self.expected)
                .field("removed", &self.removed.len())
                .finish()
        }
    }

    /// One page on the stack.
    struct Entry {
        /// The page's view controller.
        controller: Retained<NavContentController>,
        /// The rendered content inside the page's root view — a claimed
        /// page's `.transition(...)` lives on it and a claimed pop takes
        /// it into a ghost. `None` once the ghost hand-off ran.
        leaf: RefCell<Option<LiveChild>>,
        /// The rendered bar — kept for its leaves.
        #[allow(dead_code)]
        bar: BarState,
        /// The destination's reactive state.
        state: Rc<RefCell<NavigationDestinationState>>,
        /// The environment this page and its handlers resolve under.
        env: Environment,
        /// The transition this page arrives and leaves with.
        transition: NativeNavigationTransition,
        /// The entry's own watchers.
        #[allow(dead_code)]
        keep: KeepAlive,
    }

    impl fmt::Debug for Entry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Entry")
                .field("transition", &self.transition)
                .finish_non_exhaustive()
        }
    }

    /// The `UIKit` driver.
    pub(super) struct Stack {
        /// The environment children resolve against — carries this stack's
        /// model controller.
        env: OnceCell<Environment>,
        /// The render capability for inserted pages.
        renderer: OnceCell<Renderer>,
        /// The model controller — retained to answer `transition_*` and
        /// `complete_native_pop` after `NavigationController::new` hands
        /// the receiver out.
        model: OnceCell<NavigationController>,
        /// The native `UINavigationController` subclass.
        nav: OnceCell<Retained<cocoa_ui::uikit::NavigationController>>,
        /// The stack's declared transition.
        transition: AnyNavigationTransition,
        /// The pages — entry 0 is the root.
        pages: RefCell<Vec<Rc<Entry>>>,
        /// Removal transitions in flight — the stack owns the ghosts of
        /// claimed pages a pop replaced, held until `on_complete` fires.
        ghosts: Ghosts,
        /// Transactions emitted while `stack.resolve` attaches the path
        /// subscription before `build` mounts the root page at index 0.
        initial: RefCell<Option<Vec<NavigationTransaction<Held>>>>,
        /// The outstanding transaction, when any.
        pending: RefCell<Option<Pending>>,
        /// The main-thread proof.
        mtm: MainThreadMarker,
        /// Whether the stack drives a split column: a collapsed
        /// `UISplitViewController` pushes the column's top page onto the
        /// compact stack, so the root keeps its back affordance and a page
        /// appearing on a foreign bar re-shows it.
        column: bool,
    }

    impl fmt::Debug for Stack {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Stack")
                .field("pages", &self.pages.borrow().len())
                .finish_non_exhaustive()
        }
    }

    impl Stack {
        /// A driver holding only the declared transition; `prepare` wires
        /// the environment, `build` renders the root.
        pub(super) fn new(transition: AnyNavigationTransition) -> Self {
            Self {
                env: OnceCell::new(),
                renderer: OnceCell::new(),
                model: OnceCell::new(),
                nav: OnceCell::new(),
                transition,
                pages: RefCell::new(Vec::new()),
                ghosts: Ghosts::default(),
                initial: RefCell::new(Some(Vec::new())),
                pending: RefCell::new(None),
                mtm: MainThreadMarker::new().expect("views resolve on the main thread"),
                column: false,
            }
        }

        /// A stack driving one split column — the split installs the
        /// native controller as the column's `viewController`.
        pub(super) fn for_column() -> Self {
            Self {
                column: true,
                ..Self::new(AnyNavigationTransition::new(
                    waterui_backend_core::navigation::navigation_transition::automatic(),
                ))
            }
        }

        /// The column's `UINavigationController`, once `build` ran.
        pub(super) fn nav(&self) -> Retained<cocoa_ui::uikit::NavigationController> {
            self.nav
                .get()
                .expect("the stack is built before any callback that reads it")
                .clone()
        }

        /// Captures the environment the children resolve against and the
        /// render capability matching it.
        pub(super) fn prepare(&self, ctx: &RenderContext<'_>, env: Environment) {
            let _ = self.renderer.set(ctx.with_env(&env).renderer());
            let _ = self.model.set(
                env.extract::<NavigationController>()
                    .expect("the NavigationStack installs its NavigationController in the environment before rendering"),
            );
            let _ = self.env.set(env);
        }

        /// The environment children render under.
        fn env(&self) -> &Environment {
            self.env
                .get()
                .expect("`prepare` runs before any callback that reads the stack")
        }

        /// Renders the root page, installs the native controller's handlers
        /// and returns the stack's leaf.
        pub(super) fn build(self: &Rc<Self>, root: ResolvedNavigationView<Held>) -> NativeLeaf {
            let root = self.make_entry(root, Mount::Root, None);
            let nav = cocoa_ui::uikit::NavigationController::new(self.mtm, &root.controller);
            nav.set_prefers_large_titles(true);
            let driver = Rc::downgrade(self);
            nav.set_pop_handler(move |count| {
                if let Some(driver) = driver.upgrade() {
                    driver.native_pop(count);
                }
            });
            let driver = Rc::downgrade(self);
            nav.set_pop_gate(move || {
                driver
                    .upgrade()
                    .is_some_and(|driver| driver.top_attempt_pop())
            });
            let driver = Rc::downgrade(self);
            nav.set_show_handler(move |depth| {
                if let Some(driver) = driver.upgrade() {
                    driver.settled(depth);
                }
            });
            self.pages.borrow_mut().push(Rc::new(root));
            let _ = self.nav.set(nav);
            let initial = self.initial.borrow_mut().take().unwrap_or_default();
            for transaction in initial {
                self.apply_transaction(transaction, true);
            }
            // A `UINavigationController` owns the bar and the scroll insets of
            // the content it hosts — `WuiSafeAreaManaging` in the baseline —
            // so the leaf reports it through a kit host and the window root
            // hands it the whole window, not the safe-area rect.
            let host = HostView::new(self.mtm, KitRect::ZERO);
            host.set_manages_safe_area(true);
            let nav_view = self
                .nav
                .get()
                .expect("the navigation controller is built before the host mounts it")
                .view()
                .expect("a navigation controller always has a view");
            view::add_subview(&host, &nav_view);
            host.set_primary_content_handler({
                let nav_view = nav_view.clone();
                move |_| Some(nav_view.clone())
            });
            host.set_layout_handler(|host| {
                let bounds = view::bounds(host);
                if let Some(sub) = view::subviews(host).first() {
                    view::set_frame(sub, bounds);
                }
            });
            let mut leaf = NativeLeaf::new(&*host, Fill);
            leaf.keep(host);
            leaf.keep(nav_view);
            leaf
        }

        /// Renders one page: the content mounts into the entry's root
        /// view — a `HostView` handed to `NavContentController` as
        /// `controller.view` — through `LiveChild`, so a page-root
        /// `.transition(...)` is claimed by the stack (§5.5); `Bar`
        /// chrome applies on `navigationItem` as before.
        fn make_entry(
            &self,
            view: ResolvedNavigationView<Held>,
            mount: Mount,
            dismiss: Option<waterui_interaction::Dismiss>,
        ) -> Entry {
            let renderer = self
                .renderer
                .get()
                .expect("`prepare` runs before any callback that reads the stack");
            let entry_env = dismiss.map_or_else(
                || self.env().clone(),
                |dismiss| self.env().extending(waterui_core::State(dismiss)),
            );
            let entry_renderer = renderer.context().with_env(&entry_env).renderer();
            let ctx = entry_renderer.context();
            let (body, mut view) = view.split_content();
            let leaf = ctx.realize(body);
            let bar = BarState::new(view.bar_mut(), &ctx);
            let host = HostView::new(self.mtm, KitRect::ZERO);
            // Resolve each page against the same §7.1 safe-area rule the
            // macOS stack (`make_entry` below) and window root apply:
            // safe-area managers (`FixedContainer`, scroll surfaces) receive
            // `bounds` and lay out against `safe_rect` internally, while
            // non-managers (`MaterialBackground`, plain leaves) sit clear of
            // the navigation bar and home indicator.
            host.set_layout_handler(|host| {
                let context = crate::native_layout::LayoutContext::of(host);
                for subview in view::subviews(host) {
                    view::set_frame(&subview, context.content_frame(&subview));
                }
            });
            let controller = NavContentController::new(self.mtm, &host);
            let leaf = match mount {
                Mount::Top => LiveChild::mount_inserted(leaf, &host, None, &entry_env),
                Mount::Root | Mount::Below => LiveChild::mount(leaf, &host, None),
            };
            // The page root is a transparent wrapper: the tab controller's
            // scroll-surface association looks through it to the page. It
            // answers what it holds now — a popped page's content retires
            // into a ghost the host must not keep alive.
            crate::primary_content::forward_current(&host, |host| {
                view::subviews(host).into_iter().next()
            });
            // The navigation bar's top-edge tracking surface: the page's
            // declared scroll view, so large-title collapse and the search
            // field's pull-down reveal follow the list.
            controller.set_top_scroll_surface(|controller| {
                crate::primary_content::declared_scroll_view(controller.view()?.as_ref())
            });
            let root = matches!(mount, Mount::Root);
            let state = Rc::new(RefCell::new(view.take_state()));
            let transition = page_transition(view.transition(), &self.transition);
            let mut keep = KeepAlive::default();
            let mut page = self.nav_page(&bar, root, &controller, &mut keep, &state, &entry_env);
            if let Some(search) = bar.search.as_ref() {
                page.search = Some(attach_search(
                    search,
                    bar.search_suggestions.as_ref(),
                    &entry_env,
                    &entry_renderer,
                    &controller,
                    &mut keep,
                ));
            }
            page.hidden = bar.hidden.snapshot();
            controller.set_page(&page);
            keep.bind(&Foreground.resolve(&entry_env), {
                let controller = controller.clone();
                move |color| controller.set_title_color(&platform_color(&color))
            });
            if self.column {
                // A collapsed split pushes the column's own stack onto the
                // compact stack, so the page's `navigationController()` is
                // still its column nav and the page's recorded intent
                // applies to it — while the pushed stack's
                // `navigationController()` answers the compact stack,
                // whose bar carries the back affordance and must show.
                let hidden = bar.hidden.clone();
                let page_controller = cocoa_ui::objc2::rc::Weak::new(&*controller);
                controller.set_will_appear_handler(move |animated| {
                    let Some(controller) = page_controller.load() else {
                        return;
                    };
                    let Some(nav) = controller.navigationController() else {
                        return;
                    };
                    if let Some(outer) = nav.navigationController() {
                        outer.setNavigationBarHidden_animated(false, animated);
                    }
                    nav.setNavigationBarHidden_animated(hidden.snapshot(), animated);
                });
            }
            {
                let appear_state = Rc::clone(&state);
                let env = entry_env.clone();
                controller.set_appear_handler(move || {
                    appear_state.borrow_mut().appeared(&env);
                });
                let disappear_state = Rc::clone(&state);
                let env = entry_env.clone();
                controller.set_disappear_handler(move || {
                    disappear_state.borrow_mut().disappeared(&env);
                });
            }
            {
                let controller = controller.clone();
                keep.bind(&bar.hidden, move |hidden| {
                    controller.set_bar_hidden(hidden, false);
                });
            }
            Entry {
                controller,
                leaf: RefCell::new(Some(leaf)),
                bar,
                state,
                env: entry_env,
                transition,
                keep,
            }
        }

        /// Assembles the `NavPage` record from a page's bar state —
        /// title, principal, item buttons and large-title mode — watches each
        /// item's reactive visibility to refresh `controller`, and attaches
        /// the back affordance a non-root page carries.
        fn nav_page(
            &self,
            bar: &BarState,
            root: bool,
            controller: &Retained<NavContentController>,
            keep: &mut KeepAlive,
            state: &Rc<RefCell<NavigationDestinationState>>,
            entry_env: &Environment,
        ) -> NavPage {
            let built_items = Rc::new(crate::components::navigation::BuiltBarItems::build(
                bar,
                keep,
                |item, keep| self.button(item, keep),
            ));
            let mut page = NavPage {
                title: bar.title.text.clone().unwrap_or_default(),
                title_view: built_items.visible_title_view(),
                subtitle: bar.subtitle.text.clone(),
                leading: built_items.visible_leading(),
                trailing: built_items.visible_trailing(),
                bottom: built_items.visible_bottom(),
                ..NavPage::default()
            };
            built_items.watch_visibility(keep, {
                let controller = controller.clone();
                let built_items = Rc::clone(&built_items);
                move || {
                    let title_view = built_items.visible_title_view();
                    let leading = built_items.visible_leading();
                    let trailing = built_items.visible_trailing();
                    let bottom = built_items.visible_bottom();
                    controller.set_items(title_view.as_deref(), &leading, &trailing, &bottom);
                }
            });
            keep.keep(built_items);
            page.large_title = match bar.display_mode {
                NavigationTitleDisplayMode::Automatic => LargeTitle::Automatic,
                NavigationTitleDisplayMode::Inline => LargeTitle::Inline,
                NavigationTitleDisplayMode::Medium | NavigationTitleDisplayMode::Large => {
                    LargeTitle::Large
                }
            };
            // A column stack's root keeps the back affordance: a collapsed
            // split pushes the page onto the compact stack, where the
            // button returns to the sidebar column.
            page.hides_back = root && !self.column;
            if !root {
                let state = Rc::clone(state);
                let env = entry_env.clone();
                let model = self
                    .model
                    .get()
                    .expect("`prepare` runs before any callback that reads the stack")
                    .clone();
                page.on_back = Some(Rc::new(move || {
                    if state.borrow_mut().attempt_pop(&env) {
                        model.request_pop(1);
                    }
                }));
            }
            page
        }

        /// One semantic item as a `UIBarButtonItem`. An icon item carries a
        /// symbol plus an action forwarded to the rendered content's first
        /// button — `firstButton.sendActions(.primaryActionTriggered)`. A
        /// single text button is a title item the bar draws. Any other plain
        /// item is hosted as the item's custom view. The title signal feeds
        /// `accessibilityLabel`.
        fn button(&self, item: &BarItem, keep: &mut KeepAlive) -> Retained<UIBarButtonItem> {
            crate::components::navigation::button_bar_item(
                item,
                keep,
                self.mtm,
                |icon, action, keep| self.icon_item(item, icon, action, keep),
            )
        }

        /// A `View` icon under `gpu_surface`: the item is created at once
        /// with no image, and the raster the central capture produces
        /// lands through `setImage` — the task rides `keep`, so a popped
        /// or rebuilt page cancels it before it can touch a stale item.
        #[cfg(feature = "gpu_surface")]
        fn icon_item(
            &self,
            item: &BarItem,
            icon: &NativeLeaf,
            action: Option<Rc<dyn Fn()>>,
            keep: &mut KeepAlive,
        ) -> Retained<UIBarButtonItem> {
            if cocoa_ui::view::bounds(icon.view()).size.width <= 0.0
                || cocoa_ui::view::bounds(icon.view()).size.height <= 0.0
            {
                cocoa_ui::view::set_frame(item.leaf.view(), bar_item_frame(item));
                return bar_item(self.mtm, None, Some(item.leaf.view()), action);
            }
            let object = cocoa_ui::uikit::image_bar_item(self.mtm, None, action);
            let icon_view = cocoa_ui::view::retain_base(icon.view());
            let env = self.env().clone();
            let item_for_image = object.clone();
            keep.keep(executor_core::spawn_local(async move {
                let image = crate::capture_image::template_image(&icon_view, &env, 24.0).await;
                item_for_image.setImage(Some(&image));
            }));
            object
        }

        /// A `View` icon in a native-only build: the synchronous bitmap
        /// path — complete because no GPU surface can exist in the icon's
        /// subtree.
        #[cfg(not(feature = "gpu_surface"))]
        fn icon_item(
            &self,
            item: &BarItem,
            icon: &NativeLeaf,
            action: Option<Rc<dyn Fn()>>,
            _keep: &mut KeepAlive,
        ) -> Retained<UIBarButtonItem> {
            if let Some(image) = cocoa_ui::bitmap::view_template_image(icon.view(), 24.0) {
                cocoa_ui::uikit::image_bar_item(self.mtm, Some(&image), action)
            } else {
                cocoa_ui::view::set_frame(item.leaf.view(), bar_item_frame(item));
                bar_item(self.mtm, None, Some(item.leaf.view()), action)
            }
        }

        /// `didShow` reconcile: the pending transaction's removed states
        /// hear `popped` and the transaction is acknowledged — or cancelled
        /// on a mismatch, the baseline's `expectedNativeStack` check.
        fn settled(&self, depth: usize) {
            let Some(pending) = self.pending.borrow_mut().take() else {
                return;
            };
            let model = self
                .model
                .get()
                .expect("`prepare` runs before any callback that reads the stack");
            if depth == pending.expected {
                let _ = model.transition_completed(pending.id);
            } else {
                let _ = model.transition_cancelled(pending.id);
            }
            for (state, env) in pending.removed {
                state.borrow_mut().popped(&env);
            }
        }

        /// A user pop — gesture or the bar's back button — pops the last
        /// `count` kit pages and tells the model. `count` is every
        /// controller `UIKit` dropped; the stack can also carry pages
        /// pushed outside the model — an app's own `pushViewController`
        /// — which always sit above the kit pages, so only the kit
        /// pages now missing from `UIKit`'s stack pop.
        fn native_pop(&self, count: usize) {
            let count = self
                .pages
                .borrow()
                .len()
                .saturating_sub(
                    self.nav
                        .get()
                        .expect("the stack is built before any callback that reads it")
                        .viewControllers()
                        .count(),
                )
                .min(count);
            if count == 0 {
                return;
            }
            let popped: Vec<Rc<Entry>> = {
                let pages = self.pages.borrow();
                pages
                    .iter()
                    .skip(pages.len().saturating_sub(count))
                    .cloned()
                    .collect()
            };
            for entry in &popped {
                entry.state.borrow_mut().popped(&entry.env);
            }
            self.model
                .get()
                .expect("`prepare` runs before any callback that reads the stack")
                .complete_native_pop(count);
            let mut pages = self.pages.borrow_mut();
            let keep = pages.len().saturating_sub(count);
            pages.truncate(keep);
        }

        /// The top page's pop verdict for the interactive gesture.
        fn top_attempt_pop(&self) -> bool {
            self.pages
                .borrow()
                .last()
                .is_none_or(|entry| entry.state.borrow_mut().attempt_pop(&entry.env))
        }
        fn apply_transaction(&self, transaction: NavigationTransaction<Held>, initial_mount: bool) {
            // A superseded transaction is cancelled; its removed states
            // still hear `popped` — they are off the stack either way.
            if let Some(pending) = self.pending.borrow_mut().take() {
                let _ = self
                    .model
                    .get()
                    .expect("`prepare` runs before any callback that reads the stack")
                    .transition_cancelled(pending.id);
                for (state, env) in pending.removed {
                    state.borrow_mut().popped(&env);
                }
            }
            let prefix = transaction.retained_prefix.saturating_add(1);
            let mut pages = self.pages.borrow_mut();
            let cut = prefix.min(pages.len());
            let removed: Vec<Rc<Entry>> = pages.split_off(cut);
            let removed_states: Vec<(Rc<RefCell<NavigationDestinationState>>, Environment)> =
                removed
                    .iter()
                    .map(|entry| (Rc::clone(&entry.state), entry.env.clone()))
                    .collect();
            let inserted_count = transaction.inserted.len();
            let mut inserted = Vec::new();
            for (index, mut builder) in transaction.inserted.into_iter().enumerate() {
                let mount = if !initial_mount && index + 1 == inserted_count {
                    Mount::Top
                } else {
                    Mount::Below
                };
                let dismiss = builder.take_dismiss();
                inserted.push(Rc::new(self.make_entry(builder.build(), mount, dismiss)));
            }
            // A claimed top page — leaving or entering — replaces the
            // stack's own animation for this change (§5.5).
            let leaving_claimed = removed.last().is_some_and(|entry| is_claimed(&entry.leaf));
            let entering_claimed = inserted.last().is_some_and(|entry| is_claimed(&entry.leaf));
            let claimed = leaving_claimed || entering_claimed;
            if leaving_claimed && let Some(entry) = removed.last() {
                // The claimed page retires into a ghost above the page
                // beneath it and below the bars, as Hydrolysis paints the
                // moving page over the stationary one — before
                // `set_pages` removes the controller, so its pixels
                // never leave the window.
                let leaf = entry
                    .leaf
                    .borrow_mut()
                    .take()
                    .expect("a live page entry holds its child");
                let nav = self
                    .nav
                    .get()
                    .expect("the stack is built before any callback that reads it");
                let nav_view = nav
                    .view()
                    .expect("a navigation controller always has a view");
                let frame =
                    view::convert_rect(leaf.view(), view::bounds(leaf.view()), Some(&nav_view));
                nav.insert_beneath_bars(leaf.view());
                view::set_frame(leaf.view(), frame);
                retire_page(leaf, self.env(), &self.ghosts);
            }
            let animated = !initial_mount
                && !claimed
                && inserted
                    .last()
                    .or_else(|| pages.last())
                    .is_some_and(|entry| entry.transition != NativeNavigationTransition::None);
            pages.extend(inserted);
            let controllers: Vec<Retained<NavContentController>> =
                pages.iter().map(|entry| entry.controller.clone()).collect();
            self.nav
                .get()
                .expect("the stack is built before any callback that reads it")
                .set_pages(&controllers, animated);
            if initial_mount {
                let _ = self
                    .model
                    .get()
                    .expect("`prepare` runs before any callback that reads the stack")
                    .transition_completed(transaction.id);
            } else {
                *self.pending.borrow_mut() = Some(Pending {
                    id: transaction.id,
                    expected: pages.len(),
                    removed: removed_states,
                });
            }
        }
    }

    impl Sink for Stack {
        fn apply(&self, transaction: NavigationTransaction<Held>) {
            if let Some(initial) = self.initial.borrow_mut().as_mut() {
                initial.push(transaction);
                return;
            }
            self.apply_transaction(transaction, false);
        }
    }

    /// Installs `UISearchController` for `search`, keeping the search
    /// drawer's text, placeholder, active state, submit action and suggestions
    /// flowing both ways.
    fn attach_search(
        search: &NavigationSearch,
        suggestions: Option<&SlotBuilder<Held>>,
        env: &Environment,
        renderer: &Renderer,
        controller: &Retained<NavContentController>,
        keep: &mut KeepAlive,
    ) -> NavSearch {
        let prompt = search_prompt(search, env);
        let (results_host, sync_results) =
            ios_suggestions_controller(controller.mtm(), None, suggestions, renderer, keep);
        let results_view = results_host.as_ref().map(|host| view::retain_base(&**host));
        if let Some(host) = results_host {
            keep.keep(host);
        }
        let initial_active = search.active().is_some_and(Signal::snapshot);
        if initial_active {
            sync_results(true);
        }
        let config = NavSearch {
            placeholder: prompt
                .as_ref()
                .map(|prompt| prompt.snapshot().to_plain().to_string()),
            text: search.text().snapshot().to_string(),
            active: initial_active,
            results_view,
            // `.automatic`: on iOS 26 a page pushed by a collapsed split
            // carries the field in the bottom toolbar, matching the
            // platform's own `.searchable` presentation; `Stacked` would
            // pin it under the bar.
            placement: None,
            // A `.searchable` page declares no display mode, so the field
            // keeps the platform's own behaviour: tucked under the title and
            // revealed by pulling the content down.
            hides_when_scrolling: None,
        };
        let binding = search.text().clone();
        controller.set_search_change_handler(move |text| {
            if binding.snapshot().as_str() != text {
                binding.set(Str::from(text));
            }
        });
        if let Some(on_submit) = search.on_submit().cloned() {
            let env = env.clone();
            controller.set_search_submit_handler(move || {
                let _ = on_submit.call(&env);
            });
        }
        controller.set_search_active_change_handler({
            let active = search.active().cloned();
            let sync_results = Rc::clone(&sync_results);
            move |is_active| {
                if let Some(active) = active.as_ref()
                    && active.snapshot() != is_active
                {
                    active.set(is_active);
                }
                sync_results(is_active);
            }
        });
        if let Some(active) = search.active().cloned() {
            let target = controller.clone();
            let sync_results = Rc::clone(&sync_results);
            keep.bind(&active, move |is_active| {
                target.set_search_active(is_active);
                sync_results(is_active);
            });
        }
        let target = controller.clone();
        keep.bind(&search.text().clone(), move |text| {
            target.set_search_text(text.as_ref());
        });
        if let Some(prompt) = prompt {
            let target = controller.clone();
            keep.bind(&prompt, move |prompt| {
                target.set_search_placeholder(Some(&prompt.to_plain()));
            });
        }
        config
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use alloc::rc::Rc;
    use alloc::string::ToString;
    use alloc::vec::Vec;
    use core::cell::{Cell, OnceCell, RefCell};
    use core::fmt;

    use cocoa_ui::Retained;
    use cocoa_ui::appkit::{
        HostView, HostedItem, HostedSearch, SearchField, ToolbarChild, ToolbarContent,
        WindowToolbar, activate, first_button, run_animation, set_animated_alpha,
    };
    use cocoa_ui::geometry::Size as KitSize;
    use cocoa_ui::objc2_app_kit::{NSImage, NSView, NSWindowStyleMask};
    use cocoa_ui::view::{self, bounds, set_frame};
    use nami::Signal;
    use waterui_backend_core::navigation::{
        AnyNavigationTransition, NativeNavigationTransition, NavigationController,
        NavigationDestinationState, NavigationTransaction, ResolvedNavigationView,
    };
    use waterui_core::Environment;
    use waterui_core::layout::ProposalSize;

    use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext, Renderer};
    use crate::transition::live::LiveChild;

    use super::super::bar::{BarItem, BarItemIcon, BarState, bind_macos_search_field};
    use super::{Fill, Ghosts, Mount, Sink, is_claimed, page_transition, retire_page};

    /// One page on the stack.
    struct Entry {
        /// The page's host view.
        view: Retained<NSView>,
        /// The rendered content inside the entry host — a claimed
        /// page's `.transition(...)` lives on it and a claimed pop takes
        /// it into a ghost. `None` once the ghost hand-off ran.
        leaf: RefCell<Option<LiveChild>>,
        /// The rendered bar — kept for its leaves.
        bar: BarState,
        /// The destination's reactive state.
        state: Rc<RefCell<NavigationDestinationState>>,
        /// The environment this page and its handlers resolve under.
        env: Environment,
        /// The transition this page arrives and leaves with.
        transition: NativeNavigationTransition,
        /// The entry's own watchers.
        #[allow(dead_code)]
        keep: KeepAlive,
        /// This page's icon rasters — armed on the first `View` icon a
        /// publish meets; the entry's drop on pop cancels every raster in
        /// flight, so a slot can never answer for another page's item.
        #[cfg(feature = "gpu_surface")]
        icons: OnceCell<Rc<crate::toolbar::IconJobs>>,
    }

    impl fmt::Debug for Entry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Entry")
                .field("transition", &self.transition)
                .finish_non_exhaustive()
        }
    }

    /// The `AppKit` driver.
    pub(super) struct Stack {
        /// The environment children resolve against — carries this stack's
        /// model controller.
        env: OnceCell<Environment>,
        /// The render capability for inserted pages.
        renderer: OnceCell<Renderer>,
        /// The model controller.
        model: OnceCell<NavigationController>,
        /// The stack's host view.
        host: Retained<HostView>,
        /// The stack's declared transition.
        transition: AnyNavigationTransition,
        /// The pages — entry 0 is the root.
        entries: RefCell<Vec<Rc<Entry>>>,
        /// Removal transitions in flight — the stack owns the ghosts of
        /// claimed pages a pop replaced, held until `on_complete` fires.
        ghosts: Ghosts,
        /// Transactions emitted while `stack.resolve` attaches the path
        /// subscription before `build` mounts the root page at index 0.
        initial: RefCell<Option<Vec<NavigationTransaction<Held>>>>,
        /// The window's toolbar coordinator, while a titled window hosts us.
        toolbar: RefCell<Option<Retained<WindowToolbar>>>,
        /// The search field published for the current top page.
        search_field: RefCell<Option<Retained<SearchField>>>,
        /// Watchers and suggestion panel for the currently published search field.
        keep_search: RefCell<KeepAlive>,
        /// Whether the stack currently owns its chrome — `false` inside a
        /// hidden tab page.
        chrome_active: Cell<bool>,
        /// The current top entry's identity — `report_top_change`'s
        /// previous page.
        top_view: Cell<Option<usize>>,
        /// The main-thread proof.
        mtm: cocoa_ui::MainThreadMarker,
        /// A weak self-reference for callbacks — set once the driver sits
        /// inside its `Rc`.
        self_weak: OnceCell<std::rc::Weak<Self>>,
    }

    impl fmt::Debug for Stack {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Stack")
                .field("entries", &self.entries.borrow().len())
                .finish_non_exhaustive()
        }
    }

    impl Stack {
        /// A driver holding the declared transition and its host view.
        pub(super) fn new(transition: AnyNavigationTransition) -> Self {
            let mtm = cocoa_ui::MainThreadMarker::new().expect("views render on the main thread");
            Self {
                env: OnceCell::new(),
                renderer: OnceCell::new(),
                model: OnceCell::new(),
                host: HostView::new(mtm, cocoa_ui::geometry::Rect::ZERO),
                transition,
                entries: RefCell::new(Vec::new()),
                ghosts: Ghosts::default(),
                initial: RefCell::new(Some(Vec::new())),
                toolbar: RefCell::new(None),
                search_field: RefCell::new(None),
                keep_search: RefCell::new(KeepAlive::default()),
                chrome_active: Cell::new(true),
                top_view: Cell::new(None),
                mtm,
                self_weak: OnceCell::new(),
            }
        }

        /// Captures the environment and render capability.
        pub(super) fn prepare(self: &Rc<Self>, ctx: &RenderContext<'_>, env: Environment) {
            let _ = self.self_weak.set(Rc::downgrade(self));
            let _ = self.renderer.set(ctx.with_env(&env).renderer());
            let _ = self.model.set(
                env.extract::<NavigationController>()
                    .expect("the NavigationStack installs its NavigationController in the environment before rendering"),
            );
            let _ = self.env.set(env);
        }

        /// The environment children render under.
        fn env(&self) -> &Environment {
            self.env
                .get()
                .expect("`prepare` runs before any callback that reads the stack")
        }

        /// Builds the leaf: root entry pushed, layout/window/hidden
        /// handlers wired.
        pub(super) fn build(self: &Rc<Self>, root: ResolvedNavigationView<Held>) -> NativeLeaf {
            let _ = self.self_weak.set(Rc::downgrade(self));
            // The stack owns its pages' safe-area answer —
            // `WuiSafeAreaManaging` in the baseline — so the window root
            // hands it the whole window, not the safe-area rect: a page
            // touches the edge the window-drawn bar sits on and receives
            // that region as its container safe area (§7.1).
            self.host.set_manages_safe_area(true);
            let driver = Rc::clone(self);
            self.host.set_layout_handler(move |host| {
                driver.layout(host);
            });
            let driver = Rc::clone(self);
            self.host.set_window_handler(move |host| {
                driver.window_changed(host);
            });
            let driver = Rc::clone(self);
            self.host.set_hidden_handler(move |_host, hidden| {
                driver.set_chrome_active(!hidden);
            });
            let entry = self.make_entry(root, Mount::Root, None);
            self.entries.borrow_mut().push(Rc::new(entry));
            let initial = self.initial.borrow_mut().take().unwrap_or_default();
            if initial.is_empty() {
                self.place_entries();
            } else {
                for transaction in initial {
                    self.apply_transaction(transaction, true);
                }
            }
            NativeLeaf::new(&*self.host, Fill)
        }

        /// Renders one page: the content mounts into the entry's host
        /// view through `LiveChild`, so a page-root `.transition(...)`
        /// is claimed by the stack (§5.5); bar state and the hidden
        /// watcher republish chrome — `refreshChromeIfTop`.
        fn make_entry(
            &self,
            view: ResolvedNavigationView<Held>,
            mount: Mount,
            dismiss: Option<waterui_interaction::Dismiss>,
        ) -> Entry {
            let renderer = self
                .renderer
                .get()
                .expect("`prepare` runs before any callback that reads the stack");
            let entry_env = dismiss.map_or_else(
                || self.env().clone(),
                |dismiss| self.env().extending(waterui_core::State(dismiss)),
            );
            let entry_renderer = renderer.context().with_env(&entry_env).renderer();
            let ctx = entry_renderer.context();
            let (body, mut view) = view.split_content();
            let leaf = ctx.realize(body);
            let bar = BarState::new(view.bar_mut(), &ctx);
            let host = HostView::new(self.mtm, cocoa_ui::geometry::Rect::ZERO);
            let leaf = match mount {
                Mount::Top => LiveChild::mount_inserted(leaf, &host, None, &entry_env),
                Mount::Root | Mount::Below => LiveChild::mount(leaf, &host, None),
            };
            crate::primary_content::forward_current(&host, |host| {
                cocoa_ui::view::subviews(host).into_iter().next()
            });
            // The page resolves the region its top edge reached the way
            // the window root does: `content_frame` hands a safe-area
            // manager the bounds — a scroll surface reaches under the
            // window-drawn bar and insets its own content — and anything
            // else the safe-area rect (§7.1).
            host.set_layout_handler(|host| {
                let host_view: &NSView = host;
                let context = crate::native_layout::LayoutContext::of(host_view);
                for subview in cocoa_ui::view::subviews(host) {
                    set_frame(&subview, context.content_frame(&subview));
                }
            });
            let state = Rc::new(RefCell::new(view.take_state()));
            let transition = page_transition(view.transition(), &self.transition);
            let mut keep = KeepAlive::default();
            {
                let driver = self
                    .self_weak
                    .get()
                    .expect("the stack is built before any callback that reads it")
                    .clone();
                keep.watch(&bar.hidden, move |_| {
                    if let Some(driver) = driver.upgrade() {
                        driver.publish();
                    }
                });
                for item in &bar.items {
                    if let Some(visible) = &item.visible {
                        let driver = self
                            .self_weak
                            .get()
                            .expect("the stack is built before any callback that reads it")
                            .clone();
                        keep.watch(visible, move |_| {
                            if let Some(driver) = driver.upgrade() {
                                driver.publish();
                            }
                        });
                    }
                    if let Some(disabled) = &item.disabled {
                        let driver = self
                            .self_weak
                            .get()
                            .expect("the stack is built before any callback that reads it")
                            .clone();
                        keep.watch(disabled, move |_| {
                            if let Some(driver) = driver.upgrade() {
                                driver.publish();
                            }
                        });
                    }
                }
            }
            Entry {
                view: host.into_super(),
                leaf: RefCell::new(Some(leaf)),
                bar,
                state,
                env: entry_env,
                transition,
                keep,
                #[cfg(feature = "gpu_surface")]
                icons: OnceCell::new(),
            }
        }

        /// Frames every entry inside `host`: each fills the bounds, so a
        /// page touches the edge the window-drawn bar sits on —
        /// `layoutEntries`.
        fn layout(&self, host: &HostView) {
            let rect = bounds(host);
            for entry in self.entries.borrow().iter() {
                cocoa_ui::view::set_frame(&entry.view, rect);
            }
        }

        /// Window attach/detach: a titled window gets the toolbar
        /// coordinator — `WuiWindowToolbar.attached(to:)`.
        fn window_changed(&self, host: &HostView) {
            let toolbar = cocoa_ui::view::window(host)
                .filter(|window| window.styleMask().contains(NSWindowStyleMask::Titled))
                .map(|window| WindowToolbar::attached(&window));
            *self.toolbar.borrow_mut() = toolbar;
            self.publish();
        }

        /// `setNavigationChromeActive(_:)`: a containing tab hides us, so
        /// the toolbar contribution is withdrawn.
        fn set_chrome_active(&self, active: bool) {
            self.chrome_active.set(active);
            self.publish();
        }

        /// Replaces the page views to match `entries`: only the top entry
        /// shows; a `Fade` transition cross-fades — `applyEntryChange`.
        fn place_entries(&self) {
            let previous_top = self.top_view.get();
            let entries = self.entries.borrow();
            let top = entries.last().cloned();
            // A claimed top entry carries its own insertion — the stack's
            // fade is skipped for it (§5.5).
            let claimed_top = top.as_ref().is_some_and(|entry| is_claimed(&entry.leaf));
            let fade = previous_top.is_some()
                && !claimed_top
                && top
                    .as_ref()
                    .is_some_and(|entry| entry.transition == NativeNavigationTransition::Fade);
            let mut hide_after = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                let is_top = index + 1 == entries.len();
                if !cocoa_ui::view::subviews(&self.host)
                    .iter()
                    .any(|sub| **sub == *entry.view)
                {
                    self.host.add_subview(&entry.view);
                }
                if fade && is_top {
                    cocoa_ui::view::set_alpha(&entry.view, 0.0);
                    cocoa_ui::view::set_hidden(&entry.view, false);
                } else if fade {
                    // The outgoing page stays visible until the fade ends.
                    hide_after.push(entry.view.clone());
                } else {
                    cocoa_ui::view::set_hidden(&entry.view, !is_top);
                }
            }
            drop(entries);
            self.layout(&self.host);
            if fade && let Some(entry) = top {
                let shown = entry.view.clone();
                run_animation(
                    Rc::new(move || {
                        set_animated_alpha(&shown, 1.0);
                    }),
                    Rc::new(move || {
                        for view in &hide_after {
                            cocoa_ui::view::set_hidden(view, true);
                        }
                    }),
                );
            }
            self.report_top_change(previous_top);
            self.publish();
        }

        /// `appear`/`disappear` on the top edge — `pageTransitions`.
        fn report_top_change(&self, previous: Option<usize>) {
            let entries = self.entries.borrow();
            let current = entries
                .last()
                .map(|entry| std::ptr::from_ref(&**entry) as usize);
            match (previous, current) {
                (Some(previous), Some(current)) if previous == current => {}
                (_, current) => {
                    if let Some(previous) = previous
                        && let Some(old) = entries
                            .iter()
                            .find(|entry| std::ptr::from_ref(&**entry) as usize == previous)
                    {
                        old.state.borrow_mut().disappeared(&old.env);
                    }
                    if let Some(current) = current
                        && let Some(new) = entries
                            .iter()
                            .find(|entry| std::ptr::from_ref(&**entry) as usize == current)
                    {
                        new.state.borrow_mut().appeared(&new.env);
                    }
                }
            }
            self.top_view.set(current);
        }

        /// Publishes the top page's chrome into the window toolbar, or
        /// withdraws it — `updateWindowToolbar()`'s `topEntry` snapshot.
        fn publish(&self) {
            let toolbar = self.toolbar.borrow().clone();
            let Some(toolbar) = toolbar else {
                return;
            };
            let owner = std::ptr::from_ref(self) as usize;
            let withdraw = |stack: &Self| {
                toolbar.clear_content(owner);
                stack.search_field.replace(None);
                *stack.keep_search.borrow_mut() = KeepAlive::default();
            };
            if !self.chrome_active.get() {
                withdraw(self);
                return;
            }
            let entries = self.entries.borrow();
            let Some(top) = entries.last() else {
                drop(entries);
                withdraw(self);
                return;
            };
            if top.bar.hidden.snapshot() {
                drop(entries);
                withdraw(self);
                return;
            }
            let mut content = ToolbarContent {
                shows_back: entries.len() > 1,
                ..ToolbarContent::default()
            };
            if content.shows_back {
                let state = Rc::clone(&top.state);
                let env = top.env.clone();
                let model = self
                    .model
                    .get()
                    .expect("`prepare` runs before any callback that reads the stack")
                    .clone();
                content.on_back = Some(Rc::new(move || {
                    if state.borrow_mut().attempt_pop(&env) {
                        model.request_pop(1);
                    }
                }));
            }
            if let Some(text) = top.bar.title.text.clone() {
                content.title = Some(text);
            } else {
                content.title_item = Some(HostedItem {
                    view: cocoa_ui::view::retain_base(top.bar.title.leaf.view()),
                    size: measure(&top.bar.title.leaf),
                });
            }
            content.leading = top.bar.leading().map(|item| self.child(top, item));
            content.trailing = top.bar.trailing().map(|item| self.child(top, item));
            content.status = top.bar.status().map(|item| HostedItem {
                view: cocoa_ui::view::retain_base(item.leaf.view()),
                size: measure(&item.leaf),
            });
            if let Some(search) = top.bar.search.as_ref() {
                let field = SearchField::new(self.mtm);
                let mut keep_search = KeepAlive::default();
                let renderer = self
                    .renderer
                    .get()
                    .expect("`prepare` runs before any callback that reads the stack");
                bind_macos_search_field(
                    self.mtm,
                    &field,
                    search,
                    top.bar.search_suggestions.as_ref(),
                    renderer,
                    &top.env,
                    &mut keep_search,
                );
                let source_id = std::ptr::from_ref(&**top) as usize;
                self.search_field.replace(Some(field.clone()));
                *self.keep_search.borrow_mut() = keep_search;
                content.search = Some(HostedSearch { field, source_id });
            } else {
                self.search_field.replace(None);
                *self.keep_search.borrow_mut() = KeepAlive::default();
            }
            drop(entries);
            toolbar.set_content(content, owner);
        }

        /// One semantic item as a `ToolbarChild`: a `System` icon turns the
        /// item into a capsule whose action forwards to the content's first
        /// control — `firstButton`'s `performClick` — and a `View` icon or
        /// no icon hosts the content itself.
        fn child(&self, entry: &Entry, item: &BarItem) -> ToolbarChild {
            // The item's action comes from the button inside it, the way
            // `firstButton` informed `actionItem`.
            let button = first_button(item.leaf.view());
            let enabled = !item.is_disabled() && button.as_ref().is_none_or(|b| b.isEnabled());
            let action = button.as_ref().map(|button| {
                let button = button.clone();
                Rc::new(move || {
                    // SAFETY: toolbar actions fire on the main thread.
                    unsafe { activate(button.control()) };
                }) as Rc<dyn Fn()>
            });
            let label = item
                .title
                .as_ref()
                .map_or_default(|title| title.snapshot().to_plain().to_string());
            match item.icon.as_ref() {
                Some(BarItemIcon::System(name)) => ToolbarChild {
                    view: HostedItem {
                        view: cocoa_ui::view::retain_base(item.leaf.view()),
                        size: measure(&item.leaf),
                    },
                    icon: NSImage::imageWithSystemSymbolName_accessibilityDescription(
                        &objc2_foundation::NSString::from_str(name),
                        None,
                    ),
                    label,
                    action,
                    enabled,
                },
                Some(BarItemIcon::View(icon)) => {
                    let size = measure(icon);
                    set_frame(
                        icon.view(),
                        cocoa_ui::geometry::Rect::new(0.0, 0.0, size.width, size.height),
                    );
                    ToolbarChild {
                        view: HostedItem {
                            view: cocoa_ui::view::retain_base(item.leaf.view()),
                            size: measure(&item.leaf),
                        },
                        icon: Self::view_icon(self, entry, item, icon),
                        label,
                        action,
                        enabled,
                    }
                }
                None => ToolbarChild {
                    view: HostedItem {
                        view: cocoa_ui::view::retain_base(item.leaf.view()),
                        size: measure(&item.leaf),
                    },
                    icon: None,
                    label,
                    action,
                    enabled,
                },
            }
        }

        /// A `View` icon under `gpu_surface`: `None` until the central
        /// capture's raster lands in the entry's own jobs and its refresh
        /// republishes the chrome.
        #[cfg(feature = "gpu_surface")]
        fn view_icon(
            stack: &Self,
            entry: &Entry,
            item: &BarItem,
            icon: &NativeLeaf,
        ) -> Option<Retained<NSImage>> {
            stack.icon_jobs(entry).image(
                core::ptr::from_ref(item).cast::<u8>() as usize,
                icon.view(),
                18.0,
            )
        }

        /// A `View` icon in a native-only build: the synchronous bitmap
        /// path — complete because no GPU surface can exist in the icon's
        /// subtree.
        #[cfg(not(feature = "gpu_surface"))]
        fn view_icon(
            _stack: &Self,
            _entry: &Entry,
            _item: &BarItem,
            icon: &NativeLeaf,
        ) -> Option<Retained<NSImage>> {
            cocoa_ui::bitmap::view_template_image(icon.view(), 18.0)
        }

        /// The entry's icon jobs, armed on first use: a landed raster
        /// republishes the chrome through `publish`; the entry's drop on
        /// pop cancels every raster still in flight.
        #[cfg(feature = "gpu_surface")]
        fn icon_jobs<'a>(&self, entry: &'a Entry) -> &'a Rc<crate::toolbar::IconJobs> {
            entry.icons.get_or_init(|| {
                let jobs = crate::toolbar::IconJobs::new(self.env());
                let weak = self.self_weak.get().cloned();
                jobs.set_refresh(move || {
                    if let Some(stack) = weak.as_ref().and_then(std::rc::Weak::upgrade) {
                        stack.publish();
                    }
                });
                jobs
            })
        }
        fn apply_transaction(&self, transaction: NavigationTransaction<Held>, initial_mount: bool) {
            let prefix = transaction.retained_prefix.saturating_add(1);
            let mut entries = self.entries.borrow_mut();
            let cut = prefix.min(entries.len());
            let removed: Vec<Rc<Entry>> = entries.split_off(cut);
            let last = removed.len().saturating_sub(1);
            for (index, entry) in removed.iter().enumerate() {
                // Only the top page leaving ghosts: a claimed entry's
                // still-live transition host moves above the stack's
                // pages at the entry's last frame, as Hydrolysis paints
                // the moving page over the stationary one, then retires.
                if index == last
                    && let Some(leaf) = entry.leaf.borrow_mut().take()
                    && leaf.claim().is_some()
                {
                    let frame = view::frame(&entry.view);
                    view::add_subview(&self.host, leaf.view());
                    view::set_frame(leaf.view(), frame);
                    retire_page(leaf, self.env(), &self.ghosts);
                }
                cocoa_ui::view::remove_from_superview(&entry.view);
                entry.state.borrow_mut().popped(&entry.env);
            }
            let inserted_count = transaction.inserted.len();
            for (index, mut builder) in transaction.inserted.into_iter().enumerate() {
                let mount = if !initial_mount && index + 1 == inserted_count {
                    Mount::Top
                } else {
                    Mount::Below
                };
                let dismiss = builder.take_dismiss();
                entries.push(Rc::new(self.make_entry(builder.build(), mount, dismiss)));
            }
            drop(entries);
            self.place_entries();
            // `AppKit` mounts synchronously (the fade animates in place, the
            // views are already laid out) — the transaction settles now.
            let _ = self
                .model
                .get()
                .expect("`prepare` runs before any callback that reads the stack")
                .transition_completed(transaction.id);
        }
    }

    impl Sink for Stack {
        fn apply(&self, transaction: NavigationTransaction<Held>) {
            if let Some(initial) = self.initial.borrow_mut().as_mut() {
                initial.push(transaction);
                return;
            }
            self.apply_transaction(transaction, false);
        }
    }

    /// A `BarTitle`/`BarItem` leaf measured at the unspecified proposal —
    /// `sizeThatFits(WuiProposalSize())`.
    fn measure(leaf: &NativeLeaf) -> KitSize {
        let size = leaf
            .layout()
            .measure(ProposalSize {
                width: None,
                height: None,
            })
            .size;
        KitSize::new(f64::from(size.width), f64::from(size.height))
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use waterui_backend_core::navigation::{
        IntoNavigationStackLayout as _, NavigationController, NavigationPath, NavigationStack,
        NavigationTransaction, NavigationView,
    };
    use waterui_core::{Environment, State};
    use waterui_text::text;

    use super::{Held, Receiver, Sink};

    struct TestSink {
        initial: RefCell<Option<Vec<NavigationTransaction<Held>>>>,
        applied: RefCell<Vec<(bool, usize, usize)>>,
    }

    impl TestSink {
        const fn new() -> Self {
            Self {
                initial: RefCell::new(Some(Vec::new())),
                applied: RefCell::new(Vec::new()),
            }
        }

        fn finish_root_mount(&self) {
            let queued = self.initial.borrow_mut().take().unwrap_or_default();
            for transaction in queued {
                self.record(&transaction, true);
            }
        }

        fn record(&self, transaction: &NavigationTransaction<Held>, initial_mount: bool) {
            self.applied.borrow_mut().push((
                initial_mount,
                transaction.retained_prefix,
                transaction.inserted.len(),
            ));
        }
    }

    impl Sink for TestSink {
        fn apply(&self, transaction: NavigationTransaction<Held>) {
            if let Some(initial) = self.initial.borrow_mut().as_mut() {
                initial.push(transaction);
                return;
            }
            self.record(&transaction, false);
        }
    }

    #[test]
    fn prepopulated_navigation_path_defers_initial_transaction_until_root_mounts() {
        let sink = Rc::new(TestSink::new());
        let erased: Rc<dyn Sink> = sink.clone();
        let mut env = Environment::new();
        env.insert(State(NavigationController::new(Receiver {
            driver: Rc::downgrade(&erased),
        })));

        let path = NavigationPath::<i32>::new();
        path.push(1_i32);
        path.push(2_i32);

        let stack =
            NavigationStack::with_path(path.clone(), NavigationView::new("Root", text("Root")))
                .destination(|route: i32| {
                    NavigationView::new(format!("Page {route}"), text(format!("Page {route}")))
                })
                .into_layout::<Held>();

        let _root = stack.resolve(&env);
        assert!(
            sink.applied.borrow().is_empty(),
            "initial path transaction stays buffered until the root entry mounts"
        );

        sink.finish_root_mount();
        assert_eq!(
            *sink.applied.borrow(),
            alloc::vec![(true, 0, 2)],
            "draining after root mount applies the two pre-populated pages as an initial mount"
        );

        path.push(3_i32);
        assert_eq!(
            *sink.applied.borrow(),
            alloc::vec![(true, 0, 2), (false, 2, 1)],
            "subsequent path mutations apply immediately against the mounted stack"
        );
    }
}
