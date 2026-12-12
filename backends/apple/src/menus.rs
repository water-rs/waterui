//! The application's menu bar.
//!
//! On macOS the bar is planned and assembled through `waterui_apple_menu::macos`
//! in canonical Apple HIG order (`App → [File] → Edit → [View] → [custom] →
//! Window → [Help]`), merging declared `Edit` and `Window` items into the
//! standard menus and rebuilding on every reactive change. iOS builds it
//! through `waterui_apple_menu::ios`.
//!
//! The standard Window menu carries Close unless a declared menu places
//! `MenuItem::CloseWindow` itself — `CloseWindowPlacement` decides which,
//! from the declared items alone — and its chord is the application's one
//! decision, `CloseWindowChord`, which `App::into_parts` installs: ⌘W
//! unless the application binds it, ⇧⌘W then, none when it binds both.

use alloc::string::String;

use cocoa_ui::Retained;
use waterui_backend_core::Environment;
use waterui_controls::IconSlot;
use waterui_core::layout::ProposalSize;

use crate::contract::{Held, RenderContext};
use waterui_backend_core::SfSymbolProbe;

#[cfg(target_os = "macos")]
pub type PlatformMenuImage = cocoa_ui::objc2_app_kit::NSImage;
#[cfg(target_os = "ios")]
pub type PlatformMenuImage = cocoa_ui::objc2_ui_kit::UIImage;

/// Resolves a label's icon slot for native Apple menus: direct [`crate::SfSymbol`]
/// travels as a system symbol name via [`IconSlot::probe`], and any other view is
/// realized statically and rasterized into a template platform image.
pub fn resolve_menu_icon(
    icon: Option<&IconSlot<Held>>,
    env: &Environment,
) -> (Option<String>, Option<Retained<PlatformMenuImage>>) {
    let Some(slot) = icon else {
        return (None, None);
    };
    let mut probe = SfSymbolProbe::default();
    if slot.probe(&mut probe, env)
        && let Some(symbol) = probe.name()
    {
        return (Some(String::from(symbol)), None);
    }
    let Some(mtm) = cocoa_ui::MainThreadMarker::new() else {
        tracing::warn!("menu icon view could not be rasterized off the main thread");
        return (None, None);
    };
    let leaf = RenderContext::entry(env, mtm).realize(slot.build());
    let size = leaf
        .layout()
        .measure(ProposalSize {
            width: None,
            height: None,
        })
        .size;
    cocoa_ui::view::set_frame(
        leaf.view(),
        cocoa_ui::Rect::new(0.0, 0.0, f64::from(size.width), f64::from(size.height)),
    );
    (
        None,
        cocoa_ui::bitmap::view_template_image(leaf.view(), 16.0),
    )
}

#[cfg(target_os = "macos")]
pub use imp::*;

#[cfg(target_os = "macos")]
mod imp {
    use alloc::boxed::Box;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::any::Any;

    use cocoa_ui::MainThreadMarker;
    use cocoa_ui::appkit::{Application, MenuAction, MenuItem};
    use nami::{Computed, Signal};
    use waterui_apple_menu::macos::{self, AppMenuConfig};
    use waterui_backend_core::Environment;
    #[cfg(feature = "native-test")]
    use waterui_controls::menu::CloseWindowPlacement;
    use waterui_controls::menu::{Menu as DeclaredMenu, Shortcut, resolve_menu_bar_items};

    use crate::contract::Held;

    const APP_MENU_CONFIG: AppMenuConfig = AppMenuConfig {
        include_preferences_placeholder: true,
    };

    /// The standard Quit item — ⌘Q sending `terminate:` to the application —
    /// that ends the application menu. A declared `MenuItem::Quit` in a menu
    /// a window mounts renders as this same item.
    pub fn standard_quit_item(mtm: MainThreadMarker) -> MenuItem {
        macos::standard_quit_item(mtm, &macos::app_name())
    }

    /// The standard Quit item as a kit menu-tree node, for the menus built
    /// from `MenuTreeNode`s (context menus): the same title and chord, its
    /// action the same untargeted `terminate:` the application menu's item
    /// sends.
    #[cfg(any(feature = "context_menu", feature = "text_field"))]
    pub fn standard_quit_node() -> cocoa_ui::menu::MenuTreeNode {
        macos::standard_quit_node(&macos::app_name())
    }

    /// The standard Close Window item — `performClose:` sent untargeted up
    /// the responder chain, so the key window closes as its close button
    /// would close it, and `AppKit` disables the item while no window can
    /// close. Its key equivalent is the application's decided chord.
    /// The Window menu carries it unless the application declares
    /// `MenuItem::CloseWindow`; a declared one in a menu a window mounts
    /// renders as this same item.
    pub fn standard_close_window_item(mtm: MainThreadMarker, chord: Option<&Shortcut>) -> MenuItem {
        MenuItem::standard(
            mtm,
            &waterui_apple_menu::standard_close_window_command(chord),
            MenuAction::CloseWindow,
        )
    }

    /// Installs the default macOS menu bar with an explicit Close Window
    /// placement and chord, used by the native test harness.
    #[cfg(feature = "native-test")]
    pub fn install_default_with_close_window(
        mtm: MainThreadMarker,
        application: &Application,
        close_window: CloseWindowPlacement,
        close_chord: Option<&Shortcut>,
    ) {
        let plan = macos::plan_default_macos_menu_bar(
            macos::app_name(),
            APP_MENU_CONFIG,
            close_window,
            close_chord,
        );
        macos::install_macos_menu_bar_plan(mtm, application, &plan);
    }

    /// The menu bar before `app(env)` reports its declared content: nothing
    /// is declared, so the Window menu carries Close with its free chord.
    pub fn install_default(mtm: MainThreadMarker, application: &Application) {
        macos::install_default_macos_menu_bar(mtm, application, APP_MENU_CONFIG);
    }

    /// Installs `menu_bar` in canonical macOS HIG order and rebuilds the bar
    /// on every change. The returned guard keeps the watcher alive; hold it
    /// for the process.
    pub fn install_declared(
        mtm: MainThreadMarker,
        application: &Application,
        menu_bar: &Computed<Vec<DeclaredMenu<waterui_controls::label::SemanticLabel>>>,
        env: &Environment,
    ) -> Box<dyn Any> {
        let resolved = resolve_menu_bar_items::<_, Held>(menu_bar, env);
        let application = application.clone();
        let env = env.clone();
        let rebuild = {
            let resolved = resolved.clone();
            Rc::new(move || {
                let items = resolved.snapshot();
                macos::install_macos_menu_bar(
                    mtm,
                    &application,
                    &items,
                    &env,
                    &super::resolve_menu_icon,
                    APP_MENU_CONFIG,
                );
            })
        };
        rebuild();
        let guard = resolved.watch(move |_| rebuild());
        Box::new(guard)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use alloc::vec::Vec;
    use cocoa_ui::appkit::KeyModifiers;
    use cocoa_ui::menu::MenuTreeNode;
    use nami::Computed;
    use waterui_backend_core::Environment;
    use waterui_controls::label::label;
    use waterui_controls::menu::{CloseWindowChord, Command, ResolvedMenuItem};

    use crate::SfSymbol;
    use crate::contract::Held;

    #[test]
    fn sf_symbol_command_projects_directly_without_rasterization() {
        let mut env = Environment::new();
        env.insert(CloseWindowChord::new(&Computed::constant(Vec::new()), &env));
        let command = Command::builder(label("Add").icon(SfSymbol::PLUS))
            .action(|| {})
            .resolve::<Held>(&env);
        let nodes = waterui_apple_menu::menu_tree(
            &[ResolvedMenuItem::Command(command)],
            &env,
            &super::resolve_menu_icon,
        );
        let [MenuTreeNode::Command(cmd, _)] = nodes.as_slice() else {
            panic!("expected command node: {nodes:?}");
        };
        assert_eq!(cmd.symbol.as_deref(), Some("plus"));
        assert!(cmd.image.is_none());
        assert_eq!(cmd.modifiers, KeyModifiers::empty());
    }
}
