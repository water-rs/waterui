//! A standalone `NavigationView` — a page with its own navigation chrome.
//!
//! When a `NavigationController` is in the environment a stack owns the
//! chrome and this leaf renders only the content (appear/disappear still
//! fire through window attachment). Otherwise the bar is drawn in content:
//! a `UINavigationBar` plus optional inline `UISearchBar` on iOS, a material
//! header on macOS — publishing into the window toolbar instead when the
//! window is titled.

use crate::contract::{Held, NativeLeaf, RenderContext};
use waterui_backend_core::navigation::ResolvedNavigationView;

/// The `NavigationView` realization, its fields resolved against the
/// environment it is realized in.
pub fn realize_navigation_view(
    mut value: ResolvedNavigationView<Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    value.resolve_native_fields(ctx.env());
    platform::nav_view_leaf(value, ctx)
}

use super::Fill;

#[cfg(target_os = "ios")]
mod platform {

    use cocoa_ui::objc2_ui_kit::UIView;
    use cocoa_ui::uikit::{HostView, LargeTitle, NavBar, NavPage, SearchBar};
    use cocoa_ui::{MainThreadMarker, Rect, Retained, view};
    use waterui_backend_core::navigation::{
        NavigationController, NavigationSearch, NavigationTitleDisplayMode, ResolvedNavigationView,
        SlotBuilder,
    };
    use waterui_controls::theme::color::Foreground;
    use waterui_core::Str;
    use waterui_core::reactive::Signal;
    use waterui_core::resolve::Resolvable;

    use crate::components::navigation::bar::{
        BarItem, BarState, bar_color, bar_item_frame, ios_suggestions_controller, search_prompt,
    };
    use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext, Renderer};
    use crate::theme::platform_color;

    use super::Fill;
    use alloc::rc::Rc;
    use core::cell::RefCell;

    /// The standalone page: the content under an in-content `NavBar`; hosted
    /// pages render content only — the stack owns the chrome.
    #[allow(clippy::too_many_lines)]
    pub(super) fn nav_view_leaf(
        view: ResolvedNavigationView<Held>,
        ctx: &RenderContext,
    ) -> NativeLeaf {
        let (content, mut view) = view.split_content();
        let env = ctx.env();
        let mtm = ctx.mtm();
        let content = ctx.realize(content);
        let host = cocoa_ui::uikit::HostView::new(mtm, Rect::ZERO);
        view::add_subview(&host, content.view());
        // The page's own chrome (the bar and search field that may follow)
        // is not a scrolling surface; the scroll-surface search descends
        // the content only.
        host.set_scroll_surface_handler({
            let content = view::retain_base(content.view());
            move |_host| vec![content.clone()]
        });
        let state = Rc::new(RefCell::new(view.take_state()));
        let mut keep = KeepAlive::default();
        keep.keep(content);
        keep.keep(host.clone());
        keep.keep(state.clone());
        keep.keep(env.clone());

        host.set_window_handler({
            let env = env.clone();
            move |host| {
                let mut state = state.borrow_mut();
                if view::window(host).is_some() {
                    state.appeared(&env);
                } else {
                    state.disappeared(&env);
                }
            }
        });

        if env.extract::<NavigationController>().is_ok() {
            host.set_layout_handler(|host| {
                let bounds = view::bounds(host);
                if let Some(content) = view::subviews(host).first() {
                    view::set_frame(content, bounds);
                }
            });
            let mut leaf = NativeLeaf::new(&*host, Fill);
            leaf.keep(keep);
            return leaf;
        }

        // The page owns chrome: the host extends under the regions of the
        // edge its bar touches — a managing leaf — so the bar's surface
        // covers the container band while the bar itself docks clear of
        // it, and the hosted content stays clear of both regions (§7.1).
        host.set_manages_safe_area(true);

        let bar = BarState::new(view.bar_mut(), ctx);
        let bar_view = NavBar::new(mtm);
        view::add_subview(&host, &bar_view);

        let renderer = ctx.renderer();
        let search_bar = install_ios_search(
            mtm,
            &host,
            bar.search.as_ref(),
            bar.search_suggestions.as_ref(),
            &renderer,
            env,
            &mut keep,
        );

        let built_items = Rc::new(crate::components::navigation::BuiltBarItems::build(
            &bar,
            &mut keep,
            |item, keep| button(item, keep, env),
        ));
        bar_view.set_page(&page(&bar, &built_items));
        built_items.watch_visibility(&mut keep, {
            let bar_view = bar_view.clone();
            let built_items = Rc::clone(&built_items);
            move || {
                let title_view = built_items.visible_title_view();
                let leading = built_items.visible_leading();
                let trailing = built_items.visible_trailing();
                bar_view.set_items(title_view.as_deref(), &leading, &trailing);
            }
        });
        keep.keep(built_items);
        keep.bind(&Foreground.resolve(env), {
            let bar_view = bar_view.clone();
            move |color| bar_view.set_title_color(&platform_color(&color))
        });

        if let Some(color) = bar_color(&bar) {
            keep.bind(color, {
                let bar_view = bar_view.clone();
                move |color| {
                    bar_view.set_bar_color(&platform_color(&color));
                }
            });
        }
        keep.bind(&bar.hidden, {
            let bar_view = bar_view.clone();
            let host = host.clone();
            move |hidden| {
                view::set_hidden(&bar_view, hidden);
                host.set_needs_layout();
            }
        });

        host.set_layout_handler({
            let hidden = bar.hidden.clone();
            move |host| {
                let bounds = view::bounds(host);
                let mut top = bounds.origin.y;
                if !hidden.snapshot() {
                    let size = bar_view
                        .sizeThatFits(cocoa_ui::geometry::Size::new(bounds.size.width, 0.0).into());
                    // §7.1's chrome split: the bar docks clear of the
                    // container region the host's top edge reaches — the
                    // host's own inset on that edge — at its intrinsic
                    // height, and its `TopAttached` background extends
                    // upward to cover the band.
                    let band = host.safeAreaInsets().top;
                    view::set_frame(
                        &bar_view,
                        Rect::new(bounds.origin.x, top + band, bounds.size.width, size.height),
                    );
                    top += size.height + band;
                }
                if let Some(field) = &search_bar {
                    let size = field
                        .sizeThatFits(cocoa_ui::geometry::Size::new(bounds.size.width, 0.0).into());
                    view::set_frame(
                        field,
                        Rect::new(bounds.origin.x, top, bounds.size.width, size.height),
                    );
                    top += size.height;
                }
                let body_frame = Rect::new(
                    bounds.origin.x,
                    top,
                    bounds.size.width,
                    (bounds.size.height - (top - bounds.origin.y)).max(0.0),
                );
                for sub in view::subviews(host) {
                    let bar_u: &UIView = &bar_view;
                    let is_bar = *sub == *bar_u
                        || search_bar.as_ref().is_some_and(|field| {
                            let field_u: &UIView = field;
                            *sub == *field_u
                        });
                    if is_bar {
                        continue;
                    }
                    view::set_frame(&sub, body_frame);
                }
            }
        });

        // The items' actions and live titles live on the bar's leaves. A
        // title item does not host the button, so the page keeps the bar.
        keep.keep(bar);

        let mut leaf = NativeLeaf::new(&*host, Fill);
        leaf.keep(keep);
        leaf
    }

    fn install_ios_search(
        mtm: MainThreadMarker,
        host: &Retained<HostView>,
        search: Option<&NavigationSearch>,
        suggestions: Option<&SlotBuilder<Held>>,
        renderer: &Renderer,
        env: &waterui_core::Environment,
        keep: &mut KeepAlive,
    ) -> Option<Retained<SearchBar>> {
        let search = search?;
        let field = SearchBar::new(mtm);
        field.set_text(search.text().snapshot().as_ref());
        field.set_change_handler({
            let text = search.text().clone();
            move |value| {
                if text.snapshot().as_str() != value {
                    text.set(Str::from(value));
                }
            }
        });
        keep.bind(search.text(), {
            let field = field.clone();
            move |text: Str| field.set_text(text.as_ref())
        });
        if let Some(prompt) = search_prompt(search, env) {
            keep.bind(&prompt, {
                let field = field.clone();
                move |prompt| field.set_placeholder(&prompt.to_plain())
            });
        }
        if let Some(on_submit) = search.on_submit().cloned() {
            let env = env.clone();
            field.set_submit_handler(move || {
                let _ = on_submit.call(&env);
            });
        }
        let (_results_host, sync_suggestions) =
            ios_suggestions_controller(mtm, Some(host), suggestions, renderer, keep);
        let active = search.active().cloned();
        field.set_begin_editing_handler({
            let active = active.clone();
            let sync_suggestions = Rc::clone(&sync_suggestions);
            move || {
                if let Some(active) = active.as_ref()
                    && !active.snapshot()
                {
                    active.set(true);
                }
                sync_suggestions(true);
            }
        });
        field.set_end_editing_handler({
            let active = active.clone();
            let sync_suggestions = Rc::clone(&sync_suggestions);
            move || {
                if let Some(active) = active.as_ref()
                    && active.snapshot()
                {
                    active.set(false);
                }
                sync_suggestions(false);
            }
        });
        if let Some(active) = active {
            if active.snapshot() {
                field.set_active(true);
                sync_suggestions(true);
            }
            keep.bind(&active, {
                let field = field.clone();
                move |is_active| {
                    field.set_active(is_active);
                    sync_suggestions(is_active);
                }
            });
        }
        view::add_subview(host, &field);
        Some(field)
    }

    /// The standalone page chrome — no back affordance: there is nothing to
    /// pop without a controller in the environment.
    fn page(bar: &BarState, items: &crate::components::navigation::BuiltBarItems) -> NavPage {
        NavPage {
            title: bar.title.text.clone().unwrap_or_default(),
            title_view: items.visible_title_view(),
            subtitle: bar.subtitle.text.clone(),
            leading: items.visible_leading(),
            trailing: items.visible_trailing(),
            bottom: items.visible_bottom(),
            hides_back: true,
            on_back: None,
            search: None,
            large_title: match bar.display_mode {
                NavigationTitleDisplayMode::Large | NavigationTitleDisplayMode::Medium => {
                    LargeTitle::Large
                }
                NavigationTitleDisplayMode::Inline => LargeTitle::Inline,
                NavigationTitleDisplayMode::Automatic => LargeTitle::Automatic,
            },
            hidden: bar.hidden.snapshot(),
        }
    }

    /// A bar item. A symbol icon becomes a `UIBarButtonItem` image. A single
    /// text button is a title item the bar draws. A view icon or any other
    /// content is hosted as the item's custom view; the rendered control
    /// provides the action.
    fn button(
        item: &BarItem,
        keep: &mut KeepAlive,
        env: &waterui_core::Environment,
    ) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIBarButtonItem> {
        let mtm = cocoa_ui::MainThreadMarker::new().expect("views render on the main thread");
        crate::components::navigation::button_bar_item(item, keep, mtm, |icon, action, keep| {
            view_icon_item(item, icon, action, env, keep, mtm)
        })
    }

    /// A `View` icon under `gpu_surface`: the item is created at once with
    /// no image, and the raster the central capture produces lands through
    /// `setImage` — the task rides `keep`, so a rebuild or unmount cancels
    /// it before it can touch a stale item.
    #[cfg(feature = "gpu_surface")]
    fn view_icon_item(
        item: &BarItem,
        icon: &NativeLeaf,
        action: Option<Rc<dyn Fn()>>,
        env: &waterui_core::Environment,
        keep: &mut KeepAlive,
        mtm: cocoa_ui::MainThreadMarker,
    ) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIBarButtonItem> {
        if view::bounds(icon.view()).size.width <= 0.0
            || view::bounds(icon.view()).size.height <= 0.0
        {
            view::set_frame(item.leaf.view(), bar_item_frame(item));
            return cocoa_ui::uikit::bar_item(mtm, None, Some(item.leaf.view()), action);
        }
        let object = cocoa_ui::uikit::image_bar_item(mtm, None, action);
        let icon_view = view::retain_base(icon.view());
        let env = env.clone();
        let item_for_image = object.clone();
        keep.keep(executor_core::spawn_local(async move {
            let image = crate::capture_image::template_image(&icon_view, &env, 24.0).await;
            item_for_image.setImage(Some(&image));
        }));
        object
    }

    /// A `View` icon in a native-only build: the synchronous bitmap path —
    /// complete because no GPU surface can exist in the icon's subtree.
    #[cfg(not(feature = "gpu_surface"))]
    fn view_icon_item(
        item: &BarItem,
        icon: &NativeLeaf,
        action: Option<Rc<dyn Fn()>>,
        _env: &waterui_core::Environment,
        _keep: &mut KeepAlive,
        mtm: cocoa_ui::MainThreadMarker,
    ) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIBarButtonItem> {
        if let Some(image) = cocoa_ui::bitmap::view_template_image(icon.view(), 24.0) {
            cocoa_ui::uikit::image_bar_item(mtm, Some(&image), action)
        } else {
            view::set_frame(item.leaf.view(), bar_item_frame(item));
            cocoa_ui::uikit::bar_item(mtm, None, Some(item.leaf.view()), action)
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {

    use cocoa_ui::appkit::{
        HostView, HostedItem, HostedSearch, Label, SearchField, ToolbarChild, ToolbarContent,
        WindowToolbar, first_button, header_material_view, symbol_image,
    };
    use cocoa_ui::objc2_app_kit::NSWindowStyleMask;
    use cocoa_ui::text::WrapWidth;
    use cocoa_ui::{Rect, Retained, view};
    use nami::Signal;
    use waterui_backend_core::navigation::{
        NavigationController, NavigationToolbarPlacement, ResolvedNavigationView,
    };
    use waterui_core::layout::ProposalSize;

    use crate::components::navigation::bar::{
        BarItem, BarItemIcon, BarState, bar_color, bar_item_frame, bind_macos_search_field,
    };
    use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext};
    use crate::theme::platform_color;

    use super::Fill;
    use alloc::rc::Rc;
    use core::cell::RefCell;

    /// The standalone page on macOS: a material header under non-titled
    /// windows; the window toolbar when the window is titled.
    #[allow(clippy::too_many_lines)]
    pub(super) fn nav_view_leaf(
        view: ResolvedNavigationView<Held>,
        ctx: &RenderContext,
    ) -> NativeLeaf {
        let (content, mut view) = view.split_content();
        let env = ctx.env();
        let mtm = ctx.mtm();
        let content = ctx.realize(content);
        let host = HostView::new(mtm, Rect::ZERO);
        view::add_subview(&host, content.view());
        let content_view = view::retain_base(content.view());
        let state = Rc::new(RefCell::new(view.take_state()));
        let mut keep = KeepAlive::default();
        keep.keep(content);
        keep.keep(host.clone());
        keep.keep(state);
        keep.keep(env.clone());

        if env.extract::<NavigationController>().is_ok() {
            // A hosted page draws no chrome — the stack owns it — so the
            // host is a transparent wrapper: the safe-area question
            // descends into the content, and a scroll surface in it keeps
            // reaching under the window toolbar.
            crate::primary_content::forward(&host, &content_view);
            host.set_layout_handler(|host| {
                let bounds = view::bounds(host);
                if let Some(content) = view::subviews(host).first() {
                    view::set_frame(content, bounds);
                }
            });
            let mut leaf = NativeLeaf::new(&*host, Fill);
            leaf.keep(keep);
            return leaf;
        }

        // The page owns its chrome and places the content against the
        // safe area itself (`region_frame`): a scroll surface reaches
        // under the window toolbar, anything else stays clear of it
        // (§7.1). So its container hands it the whole region rather
        // than the safe-area rect — the `UIKit` page claims it the same
        // way.
        host.set_manages_safe_area(true);

        let bar = Rc::new(BarState::new(view.bar_mut(), ctx));

        // In-content chrome: a material header strip with the title and the
        // hosted item views; replaced by the window toolbar on titled
        // windows.
        let header = header_material_view(mtm);
        view::add_subview(&host, &header);
        let title = Label::new(mtm);
        if let Some(text) = &bar.title.text {
            title.set_text(text);
        }
        header.addSubview(&title);
        for item in &bar.items {
            view::set_hidden(item.leaf.view(), !item.is_visible());
            header.addSubview(item.leaf.view());
        }
        let search_field = bar.search.as_ref().map(|search| {
            let field = SearchField::new(mtm);
            bind_macos_search_field(
                mtm,
                &field,
                search,
                bar.search_suggestions.as_ref(),
                &ctx.renderer(),
                env,
                &mut keep,
            );
            header.addSubview(&field);
            field
        });
        if let Some(color) = bar_color(&bar) {
            keep.bind(color, {
                let header = header.clone();
                move |color| {
                    cocoa_ui::appkit::set_material_background(
                        &header,
                        Some(&platform_color(&color)),
                    );
                }
            });
        }
        keep.bind(&bar.hidden, {
            let host = host.clone();
            let header = header.clone();
            move |hidden| {
                view::set_hidden(&header, hidden);
                host.set_needs_layout();
            }
        });

        // A second copy for the toolbar publisher: the layout handler below
        // captures the field for the in-content header.
        let field_for_toolbar = search_field.clone();
        host.set_layout_handler({
            let bar = bar.clone();
            let header = header.clone();
            move |host| {
                let title = &title;
                let search_field = &search_field;
                let host_view: &cocoa_ui::PlatformView = host;
                let layout = crate::native_layout::LayoutContext::of(host_view);
                let bounds = view::bounds(host);
                // The chrome lays out inside the safe-area rect — the host
                // claims the safe area, so its bounds may run under the
                // window toolbar.
                let chrome = layout.safe_rect();
                // The in-content bar reserves space only while it is shown:
                // a hidden bar and one promoted into the window toolbar get
                // the same zero-height layout.
                let bar_height = if view::is_hidden(&header) { 0.0 } else { 52.0 };
                // `HostView` is flipped: the smallest y is the top edge, so
                // the header docks at the safe rect's origin and the content
                // region starts below it.
                let y = chrome.origin.y;
                if bar_height > 0.0 {
                    view::set_frame(
                        &header,
                        Rect::new(chrome.origin.x, y, chrome.size.width, bar_height),
                    );
                    // The title, items and search field are subviews of the
                    // header, so they sit in its local coordinates.
                    let title_size = title.measure(WrapWidth::Free).size;
                    view::set_frame(
                        title,
                        Rect::new(
                            (chrome.size.width - title_size.width) / 2.0,
                            (bar_height - title_size.height) / 2.0,
                            title_size.width,
                            title_size.height,
                        ),
                    );
                    let mut left = 12.0;
                    let mut right = chrome.size.width - 12.0;
                    for item in &bar.items {
                        if !item.is_visible() {
                            continue;
                        }
                        let size = bar_item_frame(item).size;
                        let leading = matches!(
                            item.placement,
                            NavigationToolbarPlacement::Cancellation
                                | NavigationToolbarPlacement::TopBarLeading
                        );
                        let x = if leading {
                            let x = left;
                            left += size.width + 8.0;
                            x
                        } else {
                            right -= size.width;
                            right
                        };
                        if !leading {
                            right -= 8.0;
                        }
                        view::set_frame(
                            item.leaf.view(),
                            Rect::new(x, (bar_height - size.height) / 2.0, size.width, size.height),
                        );
                    }
                    if let Some(field) = &search_field {
                        let width = 220.0_f64.min(chrome.size.width / 3.0);
                        view::set_frame(
                            field,
                            Rect::new(right - width, (bar_height - 28.0) / 2.0, width, 28.0),
                        );
                    }
                }
                // The content's region is everything the shown bar leaves;
                // `region_frame` hands a scroll surface the whole region and
                // clips anything else to the safe-area rect (§7.1).
                let region_top = if bar_height > 0.0 {
                    y + bar_height
                } else {
                    bounds.origin.y
                };
                let region = Rect::new(
                    bounds.origin.x,
                    region_top,
                    bounds.size.width,
                    bounds.origin.y + bounds.size.height - region_top,
                );
                for sub in view::subviews(host) {
                    if **sub == ***header {
                        continue;
                    }
                    view::set_frame(&sub, layout.region_frame(&sub, region));
                }
            }
        });

        // Titled windows: publish the chrome into the window toolbar and hide
        // the in-content header — while the bar is visible and the view is
        // effectively shown; a hidden bar or a pane hidden inside a container
        // withdraws.
        let icons = crate::toolbar::IconJobs::new(env);
        keep.keep(icons.clone());
        let toolbar = Rc::new(RefCell::new(
            Option::<cocoa_ui::Retained<WindowToolbar>>::None,
        ));
        let publish_bar = Rc::new({
            let bar = bar.clone();
            let host_weak = host.clone();
            let toolbar = toolbar.clone();
            let search_field = field_for_toolbar;
            // `gpu_surface`'s refresh arm reads `icons` after this closure;
            // without it the closure takes the outer value.
            #[cfg(feature = "gpu_surface")]
            let icons = icons.clone();
            move |host: &HostView| {
                let Some(window) = view::window(host) else {
                    return;
                };
                let titled = window.styleMask().contains(NSWindowStyleMask::Titled);
                let mut slot = toolbar.borrow_mut();
                if !titled {
                    if let Some(attached) = slot.take() {
                        attached.clear_content(Rc::as_ptr(&bar) as usize);
                        view::set_hidden(&header, false);
                        host_weak.set_needs_layout();
                    }
                    return;
                }
                if slot.is_none() {
                    *slot = Some(WindowToolbar::attached(&window));
                }
                let owner = Rc::as_ptr(&bar) as usize;
                if bar.hidden.snapshot() || view::is_hidden_in_hierarchy(host) {
                    slot.as_ref()
                        .expect("the window toolbar slot is filled just above")
                        .clear_content(owner);
                    host_weak.set_needs_layout();
                    return;
                }
                slot.as_ref()
                    .expect("the window toolbar slot is filled just above")
                    .set_content(toolbar_content(&bar, search_field.as_ref(), &icons), owner);
                view::set_hidden(&header, true);
                host_weak.set_needs_layout();
            }
        });
        // A landed icon raster republishes the chrome: `toolbar_content`
        // re-reads the slots on the next publish. Both handles are weak —
        // the jobs keep-alive owns the jobs, the handlers own the publish —
        // so neither can keep a replaced mount alive nor fire after it.
        #[cfg(feature = "gpu_surface")]
        icons.set_refresh({
            let publish = Rc::downgrade(&publish_bar);
            let host = objc2::rc::Weak::from_retained(&host);
            move || {
                if let Some(publish) = publish.upgrade()
                    && let Some(host) = host.load()
                {
                    publish(&host);
                }
            }
        });
        host.set_window_handler({
            let publish = publish_bar.clone();
            move |host| publish(host)
        });
        host.set_hidden_handler({
            let publish = publish_bar.clone();
            move |host, _hidden| publish(host)
        });
        for item in &bar.items {
            if let Some(visible) = &item.visible {
                let publish = publish_bar.clone();
                let host = host.clone();
                let item_view = view::retain_base(item.leaf.view());
                keep.watch(visible, move |visible| {
                    view::set_hidden(&item_view, !visible.into_value());
                    host.set_needs_layout();
                    publish(host.as_ref());
                });
            }
            if let Some(disabled) = &item.disabled {
                let publish = publish_bar.clone();
                let host = host.clone();
                keep.watch(disabled, move |_| publish(host.as_ref()));
            }
        }
        keep.watch(&bar.hidden, {
            let publish = publish_bar;
            let host = host.clone();
            move |_| publish(host.as_ref())
        });
        keep.keep(toolbar);

        let mut leaf = NativeLeaf::new(&*host, Fill);
        leaf.keep(keep);
        leaf.keep(bar);
        leaf
    }

    /// The toolbar contribution of the standalone bar.
    fn toolbar_content(
        bar: &Rc<BarState>,
        search_field: Option<&Retained<SearchField>>,
        icons: &Rc<crate::toolbar::IconJobs>,
    ) -> ToolbarContent {
        ToolbarContent {
            shows_back: false,
            on_back: None,
            title: bar.title.text.clone(),
            title_item: if bar.title.text.is_some() {
                None
            } else {
                let size = bar.title.leaf.layout().measure(ProposalSize {
                    width: None,
                    height: None,
                });
                Some(HostedItem {
                    view: cocoa_ui::view::retain_base(bar.title.leaf.view()),
                    size: cocoa_ui::Size::new(
                        f64::from(size.size.width),
                        f64::from(size.size.height),
                    ),
                })
            },
            leading: bar.leading().map(|item| child(item, icons)),
            trailing: bar.trailing().map(|item| child(item, icons)),
            status: bar.status().map(|item| HostedItem {
                view: cocoa_ui::view::retain_base(item.leaf.view()),
                size: bar_item_frame(item).size,
            }),
            // The field is shared with the in-content header, which the
            // toolbar hides — rehosting it here keeps one field, its text
            // and its focus.
            search: search_field.map(|field| HostedSearch {
                field: field.clone(),
                source_id: Rc::as_ptr(bar) as usize,
            }),
        }
    }

    /// A semantic item as a toolbar child: the icon in a capsule, the action
    /// forwarded to the content's own button.
    fn child(item: &BarItem, icons: &Rc<crate::toolbar::IconJobs>) -> ToolbarChild {
        let button = first_button(item.leaf.view());
        let enabled = !item.is_disabled() && button.as_ref().is_none_or(|b| b.isEnabled());
        let action = button.as_ref().map(|button| {
            let button = button.clone();
            alloc::rc::Rc::new(move || {
                // SAFETY: `activate` on a control the same leaf owns
                // is the documented way to fire its action.
                unsafe { cocoa_ui::appkit::activate(button.control()) }
            }) as alloc::rc::Rc<dyn Fn()>
        });
        ToolbarChild {
            view: HostedItem {
                view: cocoa_ui::view::retain_base(item.leaf.view()),
                size: bar_item_frame(item).size,
            },
            icon: match &item.icon {
                Some(BarItemIcon::System(symbol)) => symbol_image(symbol),
                Some(BarItemIcon::View(icon)) => {
                    let size = icon
                        .layout()
                        .measure(ProposalSize {
                            width: None,
                            height: None,
                        })
                        .size;
                    cocoa_ui::view::set_frame(
                        icon.view(),
                        Rect::new(0.0, 0.0, f64::from(size.width), f64::from(size.height)),
                    );
                    view_icon(item, icon, icons)
                }
                None => None,
            },
            label: item
                .title
                .as_ref()
                .map_or_else(String::new, |title| title.snapshot().to_plain().to_string()),
            action,
            enabled,
        }
    }

    /// A `View` icon under `gpu_surface`: `None` until the central
    /// capture's raster lands and the jobs' refresh republishes the bar.
    #[cfg(feature = "gpu_surface")]
    fn view_icon(
        item: &BarItem,
        icon: &NativeLeaf,
        icons: &Rc<crate::toolbar::IconJobs>,
    ) -> Option<Retained<cocoa_ui::objc2_app_kit::NSImage>> {
        icons.image(
            core::ptr::from_ref(item).cast::<u8>() as usize,
            icon.view(),
            18.0,
        )
    }

    /// A `View` icon in a native-only build: the synchronous bitmap path —
    /// complete because no GPU surface can exist in the icon's subtree.
    #[cfg(not(feature = "gpu_surface"))]
    fn view_icon(
        _item: &BarItem,
        icon: &NativeLeaf,
        _icons: &Rc<crate::toolbar::IconJobs>,
    ) -> Option<Retained<cocoa_ui::objc2_app_kit::NSImage>> {
        cocoa_ui::bitmap::view_template_image(icon.view(), 18.0)
    }
}
