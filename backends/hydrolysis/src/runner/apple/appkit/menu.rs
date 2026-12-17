//! The macOS menu bar for the `AppKit` host, projected through
//! `waterui-apple-menu` and `cocoa-ui`.
//!
//! The standard application menu (About, Services, Hide, Hide Others, Show
//! All, Quit), Edit menu, and Window menu are always installed so every
//! Hydrolysis macOS app has exactly one Quit item (`⌘Q` → `terminate:` →
//! `applicationShouldTerminate:`) even when `App::menu_bar` is unset or the
//! `menu` feature is off (#1831).
//!
//! When `feature = "menu"` is enabled, declared top-level menus are assembled
//! in canonical Apple HIG order (`App → [File] → Edit → [View] → [custom] →
//! Window → [Help]`) through `waterui_apple_menu::macos`, merging declared
//! `Edit` and `Window` items into the system menus; reactive changes to the
//! menu list or any nested menu rebuild the bar live.

#[cfg(feature = "menu")]
use std::cell::RefCell;
#[cfg(feature = "menu")]
use std::rc::Rc;

use cocoa_ui::MainThreadMarker;
use cocoa_ui::appkit::Application;
#[cfg(not(feature = "menu"))]
use cocoa_ui::appkit::{KeyModifiers, Menu, MenuAction, MenuItem};
#[cfg(feature = "menu")]
use nami::watcher::BoxWatcherGuard;
#[cfg(feature = "menu")]
use nami::{Computed, Signal as _};
#[cfg(feature = "menu")]
use waterui_apple_menu::macos::{self, AppMenuConfig};
#[cfg(feature = "menu")]
use waterui_controls::menu::ResolvedMenuItem;
#[cfg(feature = "menu")]
use waterui_core::Environment;

/// Installs the standard macOS menu bar with no declared menus.
#[cfg(feature = "menu")]
pub(super) fn install_default(mtm: MainThreadMarker, application: &Application) {
    macos::install_default_macos_menu_bar(mtm, application, AppMenuConfig::default());
}

/// Installs the standard macOS menu bar when `feature = "menu"` is disabled
/// (and `waterui-apple-menu` is not in the dependency graph).
#[cfg(not(feature = "menu"))]
pub(super) fn install_default(mtm: MainThreadMarker, application: &Application) {
    let name = cocoa_ui::bundle::info_string("CFBundleDisplayName")
        .or_else(|| cocoa_ui::bundle::info_string("CFBundleName"))
        .unwrap_or_else(cocoa_ui::process::name);
    let main = Menu::new(mtm, "");

    let app_menu = Menu::new(mtm, "");
    app_menu.add_item(MenuItem::new(
        mtm,
        &format!("About {name}"),
        Some(MenuAction::About),
        "",
    ));
    app_menu.add_separator();
    let services = Menu::new(mtm, "Services");
    application.set_services_menu(&services);
    app_menu.add_item(MenuItem::new(mtm, "Services", None, "").with_submenu(&services));
    app_menu.add_separator();
    app_menu.add_item(MenuItem::new(
        mtm,
        &format!("Hide {name}"),
        Some(MenuAction::Hide),
        "h",
    ));
    app_menu.add_item(
        MenuItem::new(mtm, "Hide Others", Some(MenuAction::HideOthers), "h")
            .with_key_modifiers(KeyModifiers::COMMAND | KeyModifiers::OPTION),
    );
    app_menu.add_item(MenuItem::new(
        mtm,
        "Show All",
        Some(MenuAction::ShowAll),
        "",
    ));
    app_menu.add_separator();
    app_menu.add_item(MenuItem::new(
        mtm,
        &format!("Quit {name}"),
        Some(MenuAction::Quit),
        "q",
    ));
    main.add_item(MenuItem::new(mtm, "", None, "").with_submenu(&app_menu));

    let edit_menu = Menu::new(mtm, "Edit");
    edit_menu.add_item(MenuItem::new(mtm, "Undo", Some(MenuAction::Undo), "z"));
    edit_menu.add_item(
        MenuItem::new(mtm, "Redo", Some(MenuAction::Redo), "z")
            .with_key_modifiers(KeyModifiers::COMMAND | KeyModifiers::SHIFT),
    );
    edit_menu.add_separator();
    edit_menu.add_item(MenuItem::new(mtm, "Cut", Some(MenuAction::Cut), "x"));
    edit_menu.add_item(MenuItem::new(mtm, "Copy", Some(MenuAction::Copy), "c"));
    edit_menu.add_item(MenuItem::new(mtm, "Paste", Some(MenuAction::Paste), "v"));
    edit_menu.add_item(MenuItem::new(mtm, "Delete", Some(MenuAction::Delete), ""));
    edit_menu.add_item(MenuItem::new(
        mtm,
        "Select All",
        Some(MenuAction::SelectAll),
        "a",
    ));
    main.add_item(MenuItem::new(mtm, "Edit", None, "").with_submenu(&edit_menu));

    let window_menu = Menu::new(mtm, "Window");
    window_menu.add_item(MenuItem::new(
        mtm,
        "Close",
        Some(MenuAction::CloseWindow),
        "w",
    ));
    window_menu.add_item(MenuItem::new(
        mtm,
        "Minimize",
        Some(MenuAction::Minimize),
        "m",
    ));
    window_menu.add_item(MenuItem::new(mtm, "Zoom", Some(MenuAction::Zoom), ""));
    window_menu.add_separator();
    window_menu.add_item(MenuItem::new(
        mtm,
        "Bring All to Front",
        Some(MenuAction::BringAllToFront),
        "",
    ));
    application.set_windows_menu(&window_menu);
    main.add_item(MenuItem::new(mtm, "Window", None, "").with_submenu(&window_menu));

    application.set_main_menu(&main);
}

#[cfg(feature = "menu")]
/// Keeps the reactive menu-bar watchers alive for the process lifetime.
pub(super) struct InstalledMenuBar {
    _top_watch: BoxWatcherGuard,
    _nested_watches: Rc<RefCell<Vec<BoxWatcherGuard>>>,
}

#[cfg(feature = "menu")]
fn install_resolved(
    mtm: MainThreadMarker,
    application: &Application,
    items: &[ResolvedMenuItem],
    env: &Environment,
) {
    macos::install_macos_menu_bar(
        mtm,
        application,
        items,
        env,
        &waterui_apple_menu::no_menu_icon,
        AppMenuConfig::default(),
    );
}

#[cfg(feature = "menu")]
fn watch_nested_menus(
    items: &[ResolvedMenuItem],
    rebuild: &Rc<Box<dyn Fn()>>,
    watches: &mut Vec<BoxWatcherGuard>,
) {
    for item in items {
        let ResolvedMenuItem::Menu(menu) = item else {
            continue;
        };
        let rebuild_cb = Rc::clone(rebuild);
        watches.push(menu.items().watch(move |_| rebuild_cb()));
        watch_nested_menus(&menu.items().snapshot(), rebuild, watches);
    }
}

/// Installs `menu_items` into `NSApp.mainMenu` in canonical Apple HIG order
/// and rebuilds the bar whenever the top-level menu list or any nested menu's
/// items change.
#[cfg(feature = "menu")]
pub(super) fn install_declared(
    mtm: MainThreadMarker,
    application: &Application,
    menu_items: &Computed<Vec<ResolvedMenuItem>>,
    env: &Environment,
) -> InstalledMenuBar {
    let nested_watches: Rc<RefCell<Vec<BoxWatcherGuard>>> = Rc::new(RefCell::new(Vec::new()));
    let rebuild: Rc<Box<dyn Fn()>> = Rc::new_cyclic({
        let application = application.clone();
        let menu_items = menu_items.clone();
        let env = env.clone();
        let nested_watches = Rc::clone(&nested_watches);
        move |weak_rebuild| -> Box<dyn Fn()> {
            let weak_rebuild = weak_rebuild.clone();
            Box::new(move || {
                let items = menu_items.snapshot();
                install_resolved(mtm, &application, &items, &env);
                let mut watches = Vec::new();
                if let Some(strong) = weak_rebuild.upgrade() {
                    watch_nested_menus(&items, &strong, &mut watches);
                }
                *nested_watches.borrow_mut() = watches;
            })
        }
    });
    rebuild();
    let top_watch = {
        let rebuild = Rc::clone(&rebuild);
        menu_items.watch(move |_| rebuild())
    };
    InstalledMenuBar {
        _top_watch: top_watch,
        _nested_watches: nested_watches,
    }
}

#[cfg(all(test, feature = "menu"))]
mod tests {
    use nami::{Computed, Signal as _};
    use waterui_controls::menu::{
        CloseWindowChord, CloseWindowPlacement, Menu, MenuItem, resolve_menu_bar_items,
    };
    use waterui_core::Environment;

    #[test]
    fn declared_quit_is_omitted_from_projected_tree_so_only_standard_quit_exists() {
        let mut env = Environment::new();
        let menus = Computed::constant(vec![Menu::new("File", (MenuItem::Quit,))]);
        env.insert(CloseWindowChord::standard());
        let resolved = resolve_menu_bar_items::<_, waterui_core::AnyView>(&menus, &env).snapshot();
        let nodes =
            waterui_apple_menu::menu_tree(&resolved, &env, &waterui_apple_menu::no_menu_icon);
        let [cocoa_ui::menu::MenuTreeNode::Submenu(_, children)] = nodes.as_slice() else {
            panic!("expected one File submenu, got {nodes:?}");
        };
        assert!(
            children.is_empty(),
            "declared MenuItem::Quit must be omitted on macOS because the standard App menu owns Quit"
        );
        assert_eq!(
            CloseWindowPlacement::for_declared(&resolved),
            CloseWindowPlacement::WindowMenu
        );
    }
}
