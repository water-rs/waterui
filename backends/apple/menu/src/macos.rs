//! Canonical macOS HIG menu-bar planning and `AppKit` construction shared by
//! `waterui-apple` and `hydrolysis`.
//!
//! Planning is separated from `AppKit` object construction:
//! - [`plan_macos_menu_bar`] and [`plan_default_macos_menu_bar`] build a pure
//!   [`MacOsMenuBarPlan`] in canonical Apple HIG order:
//!   `App → [File] → Edit → [View] → [custom] → Window → [Help]`.
//! - [`build_macos_menu_bar`] and [`install_macos_menu_bar`] realize a plan
//!   into `NSMenu`s and register the system Services, Window, and Help menus on
//!   `NSApplication`.

use std::collections::HashSet;
use std::slice;

use cocoa_ui::MainThreadMarker;
use cocoa_ui::appkit::{Application, KeyModifiers, Menu, MenuAction, MenuItem};
use cocoa_ui::menu::{Command, MenuTreeNode};
use nami::Signal;
use waterui_controls::menu::{
    CloseWindowChord, CloseWindowPlacement, ResolvedMenuItem, Shortcut, StandardMenu,
};
use waterui_core::Environment;

use crate::{
    IconResolver, kit_command_fields, kit_command_for_menu, menu_tree, menu_tree_item,
    standard_close_window_node,
};

/// Configuration for the leftmost macOS application menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AppMenuConfig {
    /// Whether to include a placeholder `Preferences…` (`⌘,`) item between
    /// `About` and `Services`.
    pub include_preferences_placeholder: bool,
}

/// One top-level entry in a planned macOS menu bar.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PlannedTopLevelItem {
    /// The leftmost application menu.
    App {
        /// Display name used in `About <name>`, `Hide <name>`, and `Quit <name>`.
        app_name: String,
        /// Optional items included in the application menu.
        config: AppMenuConfig,
    },
    /// A top-level submenu placed in canonical Apple HIG order.
    Menu {
        /// The standard slot this menu occupies, or `None` for a custom menu.
        slot: Option<StandardMenu>,
        /// Presentation metadata for the top-level menu header.
        header: Command,
        /// Items inside the submenu.
        items: Vec<MenuTreeNode>,
    },
    /// Any non-menu top-level item preserved in declaration order between
    /// `View` and `Window`.
    Node(MenuTreeNode),
}

/// A pure, headless plan for a macOS menu bar in canonical Apple HIG order:
/// `App → [File] → Edit → [View] → [custom] → Window → [Help]`.
#[derive(Debug, Clone)]
pub struct MacOsMenuBarPlan {
    items: Vec<PlannedTopLevelItem>,
}

impl MacOsMenuBarPlan {
    /// Top-level entries in canonical Apple HIG order.
    #[must_use]
    pub fn items(&self) -> &[PlannedTopLevelItem] {
        &self.items
    }
}

/// What this application calls itself in its own menu: bundle display name,
/// then bundle name, then the process name.
#[must_use]
pub fn app_name() -> String {
    cocoa_ui::bundle::info_string("CFBundleDisplayName")
        .or_else(|| cocoa_ui::bundle::info_string("CFBundleName"))
        .unwrap_or_else(cocoa_ui::process::name)
}

/// The standard Quit item's title (`"Quit <app_name>"`).
#[must_use]
pub fn standard_quit_title(name: &str) -> String {
    format!("Quit {name}")
}

/// The standard Quit item — `⌘Q` sending `terminate:` to the application.
#[must_use]
pub fn standard_quit_item(mtm: MainThreadMarker, name: &str) -> MenuItem {
    MenuItem::new(mtm, &standard_quit_title(name), Some(MenuAction::Quit), "q")
}

/// The standard Quit item as a kit menu-tree node (for menus built from
/// [`MenuTreeNode`]s such as context menus).
#[must_use]
pub fn standard_quit_node(name: &str) -> MenuTreeNode {
    standard_item(
        &standard_quit_title(name),
        MenuAction::Quit,
        "q",
        KeyModifiers::COMMAND,
    )
}

fn default_header(slot: StandardMenu) -> Command {
    kit_command_fields(
        String::from(slot.default_title()),
        None,
        None,
        None,
        None,
        None,
    )
}

fn standard_item(
    label: &str,
    action: MenuAction,
    key_equivalent: &str,
    modifiers: KeyModifiers,
) -> MenuTreeNode {
    MenuTreeNode::Standard(
        Command {
            label: String::from(label),
            enabled: true,
            key_equivalent: String::from(key_equivalent),
            modifiers,
            ..Command::default()
        },
        action,
    )
}

fn standard_edit_nodes() -> Vec<MenuTreeNode> {
    vec![
        standard_item("Undo", MenuAction::Undo, "z", KeyModifiers::COMMAND),
        standard_item(
            "Redo",
            MenuAction::Redo,
            "z",
            KeyModifiers::COMMAND | KeyModifiers::SHIFT,
        ),
        MenuTreeNode::Divider,
        standard_item("Cut", MenuAction::Cut, "x", KeyModifiers::COMMAND),
        standard_item("Copy", MenuAction::Copy, "c", KeyModifiers::COMMAND),
        standard_item("Paste", MenuAction::Paste, "v", KeyModifiers::COMMAND),
        standard_item("Delete", MenuAction::Delete, "", KeyModifiers::empty()),
        standard_item(
            "Select All",
            MenuAction::SelectAll,
            "a",
            KeyModifiers::COMMAND,
        ),
    ]
}

fn standard_window_nodes(
    close_window: CloseWindowPlacement,
    close_chord: Option<&Shortcut>,
) -> Vec<MenuTreeNode> {
    let mut nodes = Vec::with_capacity(5);
    if close_window == CloseWindowPlacement::WindowMenu {
        nodes.push(standard_close_window_node(close_chord));
    }
    nodes.push(standard_item(
        "Minimize",
        MenuAction::Minimize,
        "m",
        KeyModifiers::COMMAND,
    ));
    nodes.push(standard_item(
        "Zoom",
        MenuAction::Zoom,
        "",
        KeyModifiers::empty(),
    ));
    nodes.push(MenuTreeNode::Divider);
    nodes.push(standard_item(
        "Bring All to Front",
        MenuAction::BringAllToFront,
        "",
        KeyModifiers::empty(),
    ));
    nodes
}

fn normalize_dividers(nodes: Vec<MenuTreeNode>) -> Vec<MenuTreeNode> {
    let mut normalized = Vec::with_capacity(nodes.len());
    for node in nodes {
        if matches!(node, MenuTreeNode::Divider)
            && (normalized.is_empty() || matches!(normalized.last(), Some(MenuTreeNode::Divider)))
        {
            continue;
        }
        normalized.push(node);
    }
    while matches!(normalized.last(), Some(MenuTreeNode::Divider)) {
        normalized.pop();
    }
    normalized
}

fn collect_chords(nodes: &[MenuTreeNode], chords: &mut HashSet<(String, KeyModifiers)>) {
    for node in nodes {
        match node {
            MenuTreeNode::Command(cmd, _) | MenuTreeNode::Standard(cmd, _) => {
                if !cmd.key_equivalent.is_empty() {
                    chords.insert((cmd.key_equivalent.to_lowercase(), cmd.modifiers));
                }
            }
            MenuTreeNode::Submenu(_, children) => collect_chords(children, chords),
            MenuTreeNode::Divider => {}
        }
    }
}

fn merge_declared_menus(
    menus: Vec<(Command, Vec<MenuTreeNode>)>,
) -> Option<(Command, Vec<MenuTreeNode>)> {
    let mut iter = menus.into_iter();
    let (header, first_items) = iter.next()?;
    let mut merged = normalize_dividers(first_items);
    for (_, items) in iter {
        let items = normalize_dividers(items);
        if items.is_empty() {
            continue;
        }
        if !merged.is_empty() {
            merged.push(MenuTreeNode::Divider);
        }
        merged.extend(items);
    }
    Some((header, normalize_dividers(merged)))
}

fn merge_with_standard(
    slot: StandardMenu,
    standard: Vec<MenuTreeNode>,
    declared: Vec<(Command, Vec<MenuTreeNode>)>,
) -> PlannedTopLevelItem {
    let Some((header, declared_items)) = merge_declared_menus(declared) else {
        return PlannedTopLevelItem::Menu {
            slot: Some(slot),
            header: default_header(slot),
            items: normalize_dividers(standard),
        };
    };

    let mut declared_chords = HashSet::new();
    collect_chords(&declared_items, &mut declared_chords);

    let mut combined: Vec<MenuTreeNode> = standard
        .into_iter()
        .filter(|node| match node {
            MenuTreeNode::Standard(cmd, _) if !cmd.key_equivalent.is_empty() => {
                !declared_chords.contains(&(cmd.key_equivalent.to_lowercase(), cmd.modifiers))
            }
            _ => true,
        })
        .collect();

    if !declared_items.is_empty() {
        if !combined.is_empty() {
            combined.push(MenuTreeNode::Divider);
        }
        combined.extend(declared_items);
    }

    PlannedTopLevelItem::Menu {
        slot: Some(slot),
        header,
        items: normalize_dividers(combined),
    }
}

/// Plans the default macOS menu bar (`App → Edit → Window`) with no declared
/// menus.
#[must_use]
pub fn plan_default_macos_menu_bar(
    name: impl Into<String>,
    app_menu: AppMenuConfig,
    close_window: CloseWindowPlacement,
    close_chord: Option<&Shortcut>,
) -> MacOsMenuBarPlan {
    MacOsMenuBarPlan {
        items: vec![
            PlannedTopLevelItem::App {
                app_name: name.into(),
                config: app_menu,
            },
            PlannedTopLevelItem::Menu {
                slot: Some(StandardMenu::Edit),
                header: default_header(StandardMenu::Edit),
                items: normalize_dividers(standard_edit_nodes()),
            },
            PlannedTopLevelItem::Menu {
                slot: Some(StandardMenu::Window),
                header: default_header(StandardMenu::Window),
                items: normalize_dividers(standard_window_nodes(close_window, close_chord)),
            },
        ],
    }
}

/// Plans a macOS menu bar in canonical Apple HIG order from resolved declared
/// items.
///
/// Top-level menus are partitioned strictly by
/// [`ResolvedNestedMenu::standard_menu`](waterui_controls::menu::ResolvedNestedMenu::standard_menu),
/// never by title text, so localized display titles are preserved verbatim.
#[must_use]
pub fn plan_macos_menu_bar<S: 'static>(
    name: impl Into<String>,
    app_menu: AppMenuConfig,
    items: &[ResolvedMenuItem<S>],
    env: &Environment,
    resolve_icon: &IconResolver<S>,
) -> MacOsMenuBarPlan {
    let close_window = CloseWindowPlacement::for_declared(items);
    let close_chord = CloseWindowChord::of(env);

    let mut file_menus = Vec::new();
    let mut edit_menus = Vec::new();
    let mut view_menus = Vec::new();
    let mut custom_entries = Vec::new();
    let mut window_menus = Vec::new();
    let mut help_menus = Vec::new();

    for item in items {
        match item {
            ResolvedMenuItem::Menu(menu) => {
                let header = kit_command_for_menu(menu, env, resolve_icon);
                let children = menu_tree(&menu.items().snapshot(), env, resolve_icon);
                match menu.standard_menu() {
                    Some(StandardMenu::File) => file_menus.push((header, children)),
                    Some(StandardMenu::Edit) => edit_menus.push((header, children)),
                    Some(StandardMenu::View) => view_menus.push((header, children)),
                    Some(StandardMenu::Window) => window_menus.push((header, children)),
                    Some(StandardMenu::Help) => help_menus.push((header, children)),
                    Some(_) | None => custom_entries.push(PlannedTopLevelItem::Menu {
                        slot: None,
                        header,
                        items: children,
                    }),
                }
            }
            other => {
                if let Some(node) = menu_tree_item(other, env, resolve_icon) {
                    custom_entries.push(PlannedTopLevelItem::Node(node));
                }
            }
        }
    }

    let mut planned = Vec::new();
    planned.push(PlannedTopLevelItem::App {
        app_name: name.into(),
        config: app_menu,
    });

    if let Some((header, file_items)) = merge_declared_menus(file_menus) {
        planned.push(PlannedTopLevelItem::Menu {
            slot: Some(StandardMenu::File),
            header,
            items: file_items,
        });
    }

    planned.push(merge_with_standard(
        StandardMenu::Edit,
        standard_edit_nodes(),
        edit_menus,
    ));

    if let Some((header, view_items)) = merge_declared_menus(view_menus) {
        planned.push(PlannedTopLevelItem::Menu {
            slot: Some(StandardMenu::View),
            header,
            items: view_items,
        });
    }

    planned.extend(custom_entries);

    planned.push(merge_with_standard(
        StandardMenu::Window,
        standard_window_nodes(close_window, close_chord.as_ref()),
        window_menus,
    ));

    if let Some((header, help_items)) = merge_declared_menus(help_menus) {
        planned.push(PlannedTopLevelItem::Menu {
            slot: Some(StandardMenu::Help),
            header,
            items: help_items,
        });
    }

    MacOsMenuBarPlan { items: planned }
}

fn build_app_menu(
    mtm: MainThreadMarker,
    application: &Application,
    name: &str,
    config: AppMenuConfig,
) -> Menu {
    let app_menu = Menu::new(mtm, "");
    app_menu.add_item(MenuItem::new(
        mtm,
        &format!("About {name}"),
        Some(MenuAction::About),
        "",
    ));
    app_menu.add_separator();
    if config.include_preferences_placeholder {
        app_menu.add_item(MenuItem::new(mtm, "Preferences…", None, ","));
        app_menu.add_separator();
    }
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
    app_menu.add_item(standard_quit_item(mtm, name));
    app_menu
}

/// Realizes `plan` into an `AppKit` main menu bar and registers the Services,
/// Window, and (when present) Help menus on `application`.
#[must_use]
pub fn build_macos_menu_bar(
    mtm: MainThreadMarker,
    application: &Application,
    plan: &MacOsMenuBarPlan,
) -> Menu {
    let main = Menu::new(mtm, "");
    for entry in plan.items() {
        match entry {
            PlannedTopLevelItem::App { app_name, config } => {
                let app_menu = build_app_menu(mtm, application, app_name, *config);
                main.add_item(MenuItem::new(mtm, "", None, "").with_submenu(&app_menu));
            }
            PlannedTopLevelItem::Menu {
                slot,
                header,
                items,
            } => {
                let submenu = Menu::new(mtm, &header.label);
                submenu.set_nodes(items);
                match slot {
                    Some(StandardMenu::Window) => application.set_windows_menu(&submenu),
                    Some(StandardMenu::Help) => application.set_help_menu(&submenu),
                    _ => {}
                }
                main.add_item(MenuItem::submenu(mtm, header, submenu.menu()));
            }
            PlannedTopLevelItem::Node(node) => {
                main.append_nodes(slice::from_ref(node));
            }
        }
    }
    main
}

/// Realizes `plan` and installs it as `application`'s main menu bar.
pub fn install_macos_menu_bar_plan(
    mtm: MainThreadMarker,
    application: &Application,
    plan: &MacOsMenuBarPlan,
) {
    let main = build_macos_menu_bar(mtm, application, plan);
    application.set_main_menu(&main);
}

/// Installs the default macOS menu bar (`App → Edit → Window`) with no declared
/// menus.
pub fn install_default_macos_menu_bar(
    mtm: MainThreadMarker,
    application: &Application,
    app_menu: AppMenuConfig,
) {
    let close_chord = ResolvedMenuItem::<()>::close_window_chord(&[]);
    let plan = plan_default_macos_menu_bar(
        app_name(),
        app_menu,
        CloseWindowPlacement::WindowMenu,
        close_chord.as_ref(),
    );
    install_macos_menu_bar_plan(mtm, application, &plan);
}

/// Plans and installs the macOS menu bar for `items` in canonical Apple HIG
/// order.
pub fn install_macos_menu_bar<S: 'static>(
    mtm: MainThreadMarker,
    application: &Application,
    items: &[ResolvedMenuItem<S>],
    env: &Environment,
    resolve_icon: &IconResolver<S>,
    app_menu: AppMenuConfig,
) {
    let plan = plan_macos_menu_bar(app_name(), app_menu, items, env, resolve_icon);
    install_macos_menu_bar_plan(mtm, application, &plan);
}

#[cfg(test)]
mod tests {
    use cocoa_ui::appkit::{KeyModifiers, MenuAction};
    use cocoa_ui::menu::MenuTreeNode;
    use nami::{Computed, Signal};
    use waterui_controls::NoopSlot;
    use waterui_controls::label::SemanticLabel;
    use waterui_controls::menu::{
        CloseWindowChord, Command, Menu, MenuItem, ResolvedMenuItem, Shortcut, StandardMenu,
        resolve_menu_bar_items,
    };
    use waterui_core::Environment;

    use super::{
        AppMenuConfig, MacOsMenuBarPlan, PlannedTopLevelItem, plan_default_macos_menu_bar,
        plan_macos_menu_bar,
    };
    use crate::no_menu_icon;

    fn cmd(label: &'static str, shortcut: Option<Shortcut>) -> MenuItem {
        let command = Command::builder(label).action(|| {});
        let command = if let Some(shortcut) = shortcut {
            command.shortcut(shortcut)
        } else {
            command
        };
        MenuItem::Command(command)
    }

    fn resolve_with_env(
        menus: Vec<Menu<SemanticLabel>>,
    ) -> (Vec<ResolvedMenuItem<NoopSlot>>, Environment) {
        let computed = Computed::constant(menus);
        let mut env = Environment::new();
        env.insert(CloseWindowChord::new(&computed, &env));
        let resolved =
            resolve_menu_bar_items::<SemanticLabel, NoopSlot>(&computed, &env).snapshot();
        (resolved, env)
    }

    fn top_level_summary(plan: &MacOsMenuBarPlan) -> Vec<(Option<StandardMenu>, String)> {
        plan.items()
            .iter()
            .map(|entry| match entry {
                PlannedTopLevelItem::App { app_name, .. } => (None, format!("App({app_name})")),
                PlannedTopLevelItem::Menu { slot, header, .. } => (*slot, header.label.clone()),
                PlannedTopLevelItem::Node(_) => (None, String::from("<node>")),
            })
            .collect()
    }

    fn menu_items_for(plan: &MacOsMenuBarPlan, target: StandardMenu) -> (&str, &[MenuTreeNode]) {
        plan.items()
            .iter()
            .find_map(|entry| match entry {
                PlannedTopLevelItem::Menu {
                    slot: Some(slot),
                    header,
                    items,
                } if *slot == target => Some((header.label.as_str(), items.as_slice())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected top-level slot {target:?}"))
    }

    fn node_labels(nodes: &[MenuTreeNode]) -> Vec<&str> {
        nodes
            .iter()
            .map(|node| match node {
                MenuTreeNode::Command(cmd, _) | MenuTreeNode::Standard(cmd, _) => {
                    cmd.label.as_str()
                }
                MenuTreeNode::Divider => "---",
                MenuTreeNode::Submenu(cmd, _) => cmd.label.as_str(),
            })
            .collect()
    }

    #[test]
    fn canonical_hig_order_sorts_standard_slots_and_preserves_custom_order() {
        let (resolved, env) = resolve_with_env(vec![
            Menu::standard(StandardMenu::Help, (cmd("Docs", None),)),
            Menu::new("CustomB", (cmd("Action B", None),)).into_semantic(),
            Menu::standard(
                StandardMenu::Edit,
                (cmd("Find", Some(Shortcut::new('f').command())),),
            ),
            Menu::standard(
                StandardMenu::File,
                (cmd("New", Some(Shortcut::new('n').command())),),
            ),
            Menu::new("CustomA", (cmd("Action A", None),)).into_semantic(),
            Menu::standard(StandardMenu::Window, (cmd("Tile Left", None),)),
            Menu::standard(StandardMenu::View, (cmd("Zoom In", None),)),
        ]);

        let plan = plan_macos_menu_bar(
            "HydroTerm",
            AppMenuConfig::default(),
            &resolved,
            &env,
            &no_menu_icon,
        );

        assert_eq!(
            top_level_summary(&plan),
            vec![
                (None, String::from("App(HydroTerm)")),
                (Some(StandardMenu::File), String::from("File")),
                (Some(StandardMenu::Edit), String::from("Edit")),
                (Some(StandardMenu::View), String::from("View")),
                (None, String::from("CustomB")),
                (None, String::from("CustomA")),
                (Some(StandardMenu::Window), String::from("Window")),
                (Some(StandardMenu::Help), String::from("Help")),
            ]
        );
    }

    #[test]
    fn edit_menu_merges_without_duplication_and_deduplicates_overridden_chords() {
        let (resolved, env) = resolve_with_env(vec![Menu::standard(
            StandardMenu::Edit,
            (
                cmd(
                    "Copy Terminal Selection",
                    Some(Shortcut::new('c').command()),
                ),
                cmd("Paste Escaped", Some(Shortcut::new('v').command())),
                cmd("Find", Some(Shortcut::new('f').command())),
            ),
        )]);

        let plan = plan_macos_menu_bar(
            "HydroTerm",
            AppMenuConfig::default(),
            &resolved,
            &env,
            &no_menu_icon,
        );

        let edit_count = plan
            .items()
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    PlannedTopLevelItem::Menu {
                        slot: Some(StandardMenu::Edit),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(edit_count, 1, "Edit menu must not be duplicated");

        let (title, items) = menu_items_for(&plan, StandardMenu::Edit);
        assert_eq!(title, "Edit");
        assert_eq!(
            node_labels(items),
            vec![
                "Undo",
                "Redo",
                "---",
                "Cut",
                "Delete",
                "Select All",
                "---",
                "Copy Terminal Selection",
                "Paste Escaped",
                "Find",
            ]
        );

        // Verify standard Cut remains responder-chain while Copy/Paste are custom commands.
        assert!(matches!(
            &items[3],
            MenuTreeNode::Standard(cmd, MenuAction::Cut)
                if cmd.key_equivalent == "x" && cmd.modifiers == KeyModifiers::COMMAND
        ));
        assert!(matches!(
            &items[7],
            MenuTreeNode::Command(cmd, _)
                if cmd.label == "Copy Terminal Selection"
                    && cmd.key_equivalent == "c"
                    && cmd.modifiers == KeyModifiers::COMMAND
        ));
    }

    #[test]
    fn edit_chord_deduplication_collapses_orphaned_leading_divider() {
        let (resolved, env) = resolve_with_env(vec![Menu::standard(
            StandardMenu::Edit,
            (
                cmd("Custom Undo", Some(Shortcut::new('z').command())),
                cmd("Custom Redo", Some(Shortcut::new('z').command().shift())),
            ),
        )]);

        let plan = plan_macos_menu_bar(
            "App",
            AppMenuConfig::default(),
            &resolved,
            &env,
            &no_menu_icon,
        );

        let (_, items) = menu_items_for(&plan, StandardMenu::Edit);
        assert_eq!(
            node_labels(items),
            vec![
                "Cut",
                "Copy",
                "Paste",
                "Delete",
                "Select All",
                "---",
                "Custom Undo",
                "Custom Redo",
            ]
        );
    }

    #[test]
    fn window_menu_merges_with_window_menu_and_declared_close_placement() {
        // Case 1: No MenuItem::CloseWindow declared -> Close stays in standard Window menu.
        let (resolved_default_close, env_default_close) = resolve_with_env(vec![Menu::standard(
            StandardMenu::Window,
            (cmd("Next Tab", Some(Shortcut::new(']').command().shift())),),
        )]);
        let plan_default_close = plan_macos_menu_bar(
            "App",
            AppMenuConfig::default(),
            &resolved_default_close,
            &env_default_close,
            &no_menu_icon,
        );
        let (_, window_items) = menu_items_for(&plan_default_close, StandardMenu::Window);
        assert_eq!(
            node_labels(window_items),
            vec![
                "Close",
                "Minimize",
                "Zoom",
                "---",
                "Bring All to Front",
                "---",
                "Next Tab",
            ]
        );
        assert!(matches!(
            &window_items[0],
            MenuTreeNode::Standard(cmd, MenuAction::CloseWindow)
                if cmd.key_equivalent == "w" && cmd.modifiers == KeyModifiers::COMMAND
        ));

        // Case 2: MenuItem::CloseWindow declared in File -> standard Window omits Close,
        // and custom ⌘M deduplicates standard Minimize.
        let (resolved_declared_close, env_declared_close) = resolve_with_env(vec![
            Menu::standard(StandardMenu::File, (MenuItem::CloseWindow,)),
            Menu::standard(
                StandardMenu::Window,
                (cmd("Custom Minimize", Some(Shortcut::new('m').command())),),
            ),
        ]);
        let plan_declared_close = plan_macos_menu_bar(
            "App",
            AppMenuConfig::default(),
            &resolved_declared_close,
            &env_declared_close,
            &no_menu_icon,
        );
        let (_, window_items) = menu_items_for(&plan_declared_close, StandardMenu::Window);
        assert_eq!(
            node_labels(window_items),
            vec![
                "Zoom",
                "---",
                "Bring All to Front",
                "---",
                "Custom Minimize"
            ]
        );
        let (_, file_items) = menu_items_for(&plan_declared_close, StandardMenu::File);
        assert!(matches!(
            file_items,
            [MenuTreeNode::Standard(cmd, MenuAction::CloseWindow)]
                if cmd.label == "Close"
                    && cmd.key_equivalent == "w"
                    && cmd.modifiers == KeyModifiers::COMMAND
        ));
    }

    #[test]
    fn localized_cjk_titles_slot_and_merge_by_standard_menu_variant_only() {
        let (resolved, env) = resolve_with_env(vec![
            Menu::new("도움말", (cmd("매뉴얼", None),))
                .standard_menu(StandardMenu::Help)
                .into_semantic(),
            // Untagged menu titled "Edit" must stay a custom menu, never merged by title.
            Menu::new("Edit", (cmd("Custom Tool", None),)).into_semantic(),
            Menu::new("編集", (cmd("検索", Some(Shortcut::new('f').command())),))
                .standard_menu(StandardMenu::Edit)
                .into_semantic(),
            Menu::new("文件", (cmd("新建", Some(Shortcut::new('n').command())),))
                .standard_menu(StandardMenu::File)
                .into_semantic(),
            Menu::new("ウィンドウ", (cmd("前のタブ", None),))
                .standard_menu(StandardMenu::Window)
                .into_semantic(),
            Menu::new("显示", (cmd("全屏", None),))
                .standard_menu(StandardMenu::View)
                .into_semantic(),
        ]);

        let plan = plan_macos_menu_bar(
            "App",
            AppMenuConfig::default(),
            &resolved,
            &env,
            &no_menu_icon,
        );

        assert_eq!(
            top_level_summary(&plan),
            vec![
                (None, String::from("App(App)")),
                (Some(StandardMenu::File), String::from("文件")),
                (Some(StandardMenu::Edit), String::from("編集")),
                (Some(StandardMenu::View), String::from("显示")),
                (None, String::from("Edit")),
                (Some(StandardMenu::Window), String::from("ウィンドウ")),
                (Some(StandardMenu::Help), String::from("도움말")),
            ]
        );

        let (edit_title, edit_items) = menu_items_for(&plan, StandardMenu::Edit);
        assert_eq!(edit_title, "編集");
        assert!(node_labels(edit_items).contains(&"Copy"));
        assert_eq!(node_labels(edit_items).last(), Some(&"検索"));
    }

    #[test]
    fn multiple_menus_with_same_standard_slot_merge_cleanly_with_dividers() {
        let (resolved, env) = resolve_with_env(vec![
            Menu::new(
                "文件",
                (
                    MenuItem::Divider,
                    cmd("New", None),
                    MenuItem::Divider,
                    MenuItem::Divider,
                ),
            )
            .standard_menu(StandardMenu::File)
            .into_semantic(),
            Menu::standard(StandardMenu::File, ()),
            Menu::standard(
                StandardMenu::File,
                (MenuItem::Divider, cmd("Export", None), MenuItem::Divider),
            ),
            Menu::standard(
                StandardMenu::Edit,
                (cmd("Find", Some(Shortcut::new('f').command())),),
            ),
            Menu::standard(StandardMenu::Edit, (cmd("Replace", None),)),
        ]);

        let plan = plan_macos_menu_bar(
            "App",
            AppMenuConfig::default(),
            &resolved,
            &env,
            &no_menu_icon,
        );

        let (file_title, file_items) = menu_items_for(&plan, StandardMenu::File);
        assert_eq!(file_title, "文件");
        assert_eq!(node_labels(file_items), vec!["New", "---", "Export"]);

        let (_, edit_items) = menu_items_for(&plan, StandardMenu::Edit);
        assert_eq!(
            node_labels(edit_items),
            vec![
                "Undo",
                "Redo",
                "---",
                "Cut",
                "Copy",
                "Paste",
                "Delete",
                "Select All",
                "---",
                "Find",
                "---",
                "Replace",
            ]
        );
    }

    #[test]
    fn default_plan_has_app_edit_window_and_respects_app_menu_config() {
        let close = Shortcut::new('w').command();
        let plan = plan_default_macos_menu_bar(
            "Demo",
            AppMenuConfig {
                include_preferences_placeholder: true,
            },
            waterui_controls::menu::CloseWindowPlacement::WindowMenu,
            Some(&close),
        );

        assert_eq!(
            top_level_summary(&plan),
            vec![
                (None, String::from("App(Demo)")),
                (Some(StandardMenu::Edit), String::from("Edit")),
                (Some(StandardMenu::Window), String::from("Window")),
            ]
        );
        assert!(matches!(
            &plan.items()[0],
            PlannedTopLevelItem::App {
                app_name,
                config: AppMenuConfig {
                    include_preferences_placeholder: true,
                },
            } if app_name == "Demo"
        ));
    }
}
