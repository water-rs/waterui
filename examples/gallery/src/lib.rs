//! `WaterUI` Control Catalog — a Material Design 3 component gallery.
//!
//! The layout is a navigation drawer beside a detail pane (a [`NavigationSplitView`],
//! which collapses the drawer to a rail on narrow windows). The drawer lists the
//! framework's controls grouped by category; each group header expands or collapses
//! its items. Selecting a control shows it live and interactive in the detail area —
//! including its style/variant options — so the catalog demonstrates each control's
//! behavior directly.
//!
//! Each detail page is the control's standard case from `waterui-catalog`, the
//! same view every backend's gallery renders.

use mdi::Icon;
use mdi::form_textbox;
use mdi::format_list_bulleted;
use mdi::gauge;
use mdi::gesture_tap_button;
use mdi::home;
use mdi::numeric;
use mdi::text_box_outline;
use mdi::toggle_switch;
use mdi::tune;
use waterui::app::{App, Windows};
use waterui::navigation::{NavigationSplitView, NavigationView};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;
use waterui::theme::color::Foreground;
use waterui_catalog as cases;
use waterui_icons_material_icon as mdi;

/// A category grouping in the navigation sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Actions,
    Inputs,
    Selection,
    Display,
}

impl Category {
    const ALL: [Self; 4] = [Self::Actions, Self::Inputs, Self::Selection, Self::Display];

    const fn title(self) -> &'static str {
        match self {
            Self::Actions => "Actions",
            Self::Inputs => "Inputs",
            Self::Selection => "Selection",
            Self::Display => "Display",
        }
    }
}

/// The control indices belonging to a sidebar group, in catalog order.
fn group_item_indices(group: usize) -> Vec<usize> {
    let category = Category::ALL[group];
    controls()
        .iter()
        .enumerate()
        .filter(|(_, control)| control.category == category)
        .map(|(index, _)| index)
        .collect()
}

/// A single catalog entry: a control with its drawer icon and its standard
/// `waterui-catalog` case.
struct Control {
    title: &'static str,
    icon: fn() -> Icon,
    category: Category,
    case: fn() -> AnyView,
}

/// The catalog, in drawer order.
fn controls() -> Vec<Control> {
    vec![
        Control {
            title: "Buttons",
            icon: gesture_tap_button,
            category: Category::Actions,
            case: || AnyView::new(cases::controls::button_styles()),
        },
        Control {
            title: "Text Field",
            icon: form_textbox,
            category: Category::Inputs,
            case: || AnyView::new(cases::controls::text_field_filled()),
        },
        Control {
            title: "Slider",
            icon: tune,
            category: Category::Inputs,
            case: || AnyView::new(cases::controls::slider_value()),
        },
        Control {
            title: "Stepper",
            icon: numeric,
            category: Category::Inputs,
            case: || AnyView::new(cases::controls::stepper_value()),
        },
        Control {
            title: "Toggle",
            icon: toggle_switch,
            category: Category::Selection,
            case: || AnyView::new(cases::controls::toggle_states()),
        },
        Control {
            title: "Picker",
            icon: format_list_bulleted,
            category: Category::Selection,
            case: || AnyView::new(cases::containers::picker_menu()),
        },
        Control {
            title: "Label",
            icon: text_box_outline,
            category: Category::Display,
            case: || AnyView::new(cases::containers::label_title()),
        },
        Control {
            title: "Progress",
            icon: gauge,
            category: Category::Display,
            case: || AnyView::new(cases::controls::progress_styles()),
        },
        Control {
            title: "Pager",
            icon: home,
            category: Category::Display,
            case: || AnyView::new(cases::structure::pager_pages()),
        },
    ]
}

// ---------------------------------------------------------------------------
// Layout: collapsible grouped navigation sidebar + detail
// ---------------------------------------------------------------------------

/// The whole catalog: a single, stable [`NavigationSplitView`] (no `watch` at the
/// root, so it is never rebuilt as a unit). The split places the sidebar and detail
/// panes and collapses the sidebar to a rail on narrow windows.
fn catalog(
    selected: &Binding<Option<usize>>,
    groups_open: Vec<Binding<bool>>,
) -> impl View + use<> {
    let sidebar_selected = selected.clone();
    NavigationSplitView::new(
        selected,
        move || sidebar(&sidebar_selected, &groups_open),
        control_detail,
    )
    .sidebar_width(ColumnWidth::new(240.0, 320.0, 480.0))
    .placeholder(placeholder)
}

/// Sidebar: a native collapsible-section [`List`] bound to `selected` and each
/// category's `groups_open` binding.
fn sidebar(selected: &Binding<Option<usize>>, groups_open: &[Binding<bool>]) -> impl View + use<> {
    let section_for = |group: usize| {
        let category = Category::ALL[group];
        let rows: Vec<_> = group_item_indices(group)
            .into_iter()
            .map(|index| {
                let control = &controls()[index];
                let title = control.title;
                let icon = control.icon;
                (move || hstack((icon().width(20.0).height(20.0), text(title))).spacing(10.0))
                    .tag(index)
            })
            .collect();
        Section::new(category.title())
            .expanded(&groups_open[group])
            .content(rows)
    };

    List::content((
        section_for(0),
        section_for(1),
        section_for(2),
        section_for(3),
    ))
    .selection(selected)
}

/// The detail pane for the selected control: its title (in the navigation bar)
/// and its standard case.
fn control_detail(index: usize) -> NavigationView<impl View + use<>> {
    let all = controls();
    let control = &all[index];
    NavigationView::new(control.title, (control.case)().padding_with(20.0))
}

/// Shown before any control is selected (wide layouts).
fn placeholder() -> impl View {
    vstack((
        text("WaterUI Controls").title().foreground(Foreground),
        text("Choose a control from the navigation drawer to see it live.")
            .body()
            .muted(),
    ))
    .spacing(10.0)
    .padding()
}

/// The window-scoped catalog state: the selected control and one open-flag per
/// group.
type CatalogState = (Binding<Option<usize>>, Vec<Binding<bool>>);

/// Builds fresh catalog state: `selected` starts on the first control and every
/// group starts expanded.
fn new_state() -> CatalogState {
    let selected = Binding::container(Some(0));
    let groups_open = Category::ALL.iter().map(|_| binding(true)).collect();
    (selected, groups_open)
}

/// Self-contained entry for previews and embedding.
#[preview]
pub fn demo() -> impl View {
    let (selected, groups_open) = new_state();
    catalog(&selected, groups_open)
}

/// Builds the gallery app, owning its selection and drawer state at window scope.
#[must_use]
pub fn app(env: Environment) -> App<impl Windows> {
    // Own all mutable state at the window scope so it persists across rebuilds.
    let (selected, groups_open) = new_state();
    App::new(env).window(Window::new("", move || {
        catalog(&selected, groups_open.clone())
    }))
}

#[cfg(test)]
mod tests {
    use super::{catalog, demo, new_state};
    use core::time::Duration;
    use hydrolysis_m3::Material3;

    use waterui_testing::{OffscreenApp, Role, UiBuilder};

    /// Selecting each control in turn shows its demo — a smoke test that every
    /// catalog entry resolves and renders (the per-component MD3 visual review was
    /// done out-of-band with GPU snapshots).
    #[waterui::test(viewport = (1100, 760))]
    fn every_control_renders_its_demo(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));
        let controls = [
            ("Text Field", "Name"),
            ("Slider", "Volume"),
            ("Stepper", "Quantity"),
            ("Toggle", "Bluetooth"),
            ("Picker", "Size"),
            ("Label", "Inbox"),
            ("Progress", "Downloading"),
            ("Pager", "ようこそ"),
            ("Buttons", "Prominent"),
        ];
        for (item, confirm) in controls {
            app.query().role(Role::LIST_ITEM).label(item).tap();
            assert!(
                app.query()
                    .label_contains(confirm)
                    .wait_for_existence(Duration::from_secs(3)),
                "demo for {item} should render (waiting for {confirm})"
            );
        }
    }

    /// The drawer lists every group header and control, and the detail pane shows
    /// the selected control's live demo.
    #[waterui::test(viewport = (1100, 760))]
    fn catalog_lists_controls(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));
        for section in ["Actions", "Inputs", "Selection", "Display"] {
            app.query().label(section).assert_exists();
        }
        for control in ["Buttons", "Toggle", "Slider", "Picker", "Label"] {
            app.query().label(control).assert_exists();
        }
        app.query().label_contains("Prominent").assert_exists();
    }

    /// Selecting a control shows its live demo in the detail pane.
    #[waterui::test(viewport = (1100, 760))]
    fn selecting_control_shows_demo(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));
        app.query().role(Role::LIST_ITEM).label("Toggle").tap();
        assert!(
            app.query()
                .label_contains("Bluetooth")
                .wait_for_existence(Duration::from_secs(3)),
            "the Toggle demo should render after selection"
        );
    }

    /// Collapsing a group removes its items (and releases their space), while the
    /// rest of the catalog stays intact.
    #[waterui::test(viewport = (1100, 760))]
    fn collapsing_group_removes_items(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));
        app.query().label("Slider").assert_exists();
        // Tap the Inputs group header to collapse it.
        app.query().label("Inputs").tap();
        assert!(
            app.query()
                .label("Slider")
                .wait_for_nonexistence(Duration::from_secs(3)),
            "collapsing a group should remove its items"
        );
        app.query().label("Buttons").assert_exists();
        app.query().label_contains("Prominent").assert_exists();
    }

    /// Re-expanding a collapsed group restores its items: the transition's enter
    /// path brings the rows back (and they settle into the accessibility tree).
    #[waterui::test(viewport = (1100, 760))]
    fn expanding_group_restores_items(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));
        // Collapse Inputs, then expand it again.
        app.query().label("Inputs").tap();
        assert!(
            app.query()
                .label("Slider")
                .wait_for_nonexistence(Duration::from_secs(3)),
            "collapsing should remove the group's items"
        );
        app.query().label("Inputs").tap();
        assert!(
            app.query()
                .label("Slider")
                .wait_for_existence(Duration::from_secs(3)),
            "re-expanding should restore the group's items"
        );
    }

    /// Selecting the Toggle case and flipping its switch and checkbox through
    /// accessibility updates their exposed checked state. The two styles
    /// report different accesskit roles (`Switch` vs. `CheckBox`), so this
    /// also pins that `ToggleStyle` maps to distinct accessibility semantics
    /// rather than one shared role.
    #[waterui::test(viewport = (1100, 760))]
    fn toggle_case_flips_switch_and_checkbox(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));

        app.query().role(Role::LIST_ITEM).label("Toggle").tap();
        assert!(
            app.query()
                .role(Role::SWITCH)
                .label("Wi-Fi")
                .wait_for_existence(Duration::from_secs(3)),
            "the Toggle case should render its Wi-Fi switch"
        );
        app.query()
            .role(Role::SWITCH)
            .label("Wi-Fi")
            .checked(true)
            .assert_exists();
        app.query()
            .role(Role::CHECKBOX)
            .label("同意条款")
            .checked(true)
            .assert_exists();

        app.query().role(Role::SWITCH).label("Wi-Fi").tap();
        app.query()
            .role(Role::SWITCH)
            .label("Wi-Fi")
            .checked(false)
            .assert_exists();

        app.query().role(Role::CHECKBOX).label("同意条款").tap();
        app.query()
            .role(Role::CHECKBOX)
            .label("同意条款")
            .checked(false)
            .assert_exists();
    }

    /// Selecting the Stepper case and driving it through accessibility
    /// increment/decrement moves its value by the stepper's step of `1`.
    #[waterui::test(viewport = (1100, 760))]
    fn stepper_case_increment_decrement_updates_quantity(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));

        app.query().role(Role::LIST_ITEM).label("Stepper").tap();
        assert!(
            app.query()
                .label("Quantity")
                .wait_for_existence(Duration::from_secs(3)),
            "the Stepper case should render its Quantity stepper"
        );
        app.query().label("Quantity").value("3").increment();
        assert!(
            app.query()
                .label("Quantity")
                .value("4")
                .wait_for_existence(Duration::from_secs(3)),
            "incrementing the stepper should raise its value by one"
        );
        app.query().label("Quantity").value("4").decrement();
        assert!(
            app.query()
                .label("Quantity")
                .value("3")
                .wait_for_existence(Duration::from_secs(3)),
            "decrementing the stepper should restore its value"
        );
    }

    /// Selecting the Text Field case and setting its text through
    /// accessibility updates the field's value.
    #[waterui::test(viewport = (1100, 760))]
    fn text_field_case_set_text_updates_value(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));

        app.query().role(Role::LIST_ITEM).label("Text Field").tap();
        assert!(
            app.query()
                .role(Role::TEXT_INPUT)
                .label("Name")
                .wait_for_existence(Duration::from_secs(3)),
            "the Text Field case should render its Name field"
        );
        app.query()
            .role(Role::TEXT_INPUT)
            .label("Name")
            .set_text("Ada Lovelace");
        assert!(
            app.query()
                .role(Role::TEXT_INPUT)
                .label("Name")
                .value("Ada Lovelace")
                .wait_for_existence(Duration::from_secs(3)),
            "the field should expose the text it was given"
        );
    }

    /// A full navigation flow: the catalog opens on the first control
    /// (Buttons), so its title is the initial detail heading. Collapsing and
    /// re-expanding a group (Selection) restores its items, and selecting a
    /// control from the re-expanded group swaps the detail heading — which
    /// the [`NavigationView`](waterui::navigation::NavigationView) backend
    /// exposes as accesskit's `Header` role — to that control's title.
    #[waterui::test(viewport = (1100, 760))]
    fn expanding_a_collapsed_group_and_selecting_its_control_switches_the_heading(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app = ui.mount(move || catalog(&selected, groups_open.clone()));

        assert!(
            app.query()
                .role(Role::HEADER)
                .label("Buttons")
                .wait_for_existence(Duration::from_secs(3)),
            "the catalog should open on the Buttons heading"
        );

        // Collapse the Selection group (Toggle + Picker), then re-expand it.
        app.query().label("Selection").tap();
        assert!(
            app.query()
                .label("Toggle")
                .wait_for_nonexistence(Duration::from_secs(3)),
            "collapsing Selection should remove its items"
        );
        app.query().label("Selection").tap();
        assert!(
            app.query()
                .label("Toggle")
                .wait_for_existence(Duration::from_secs(3)),
            "re-expanding Selection should restore its items"
        );

        // Selecting Toggle from the re-expanded group swaps the detail heading.
        app.query().role(Role::LIST_ITEM).label("Toggle").tap();
        assert!(
            app.query()
                .role(Role::HEADER)
                .label("Toggle")
                .wait_for_existence(Duration::from_secs(3)),
            "the detail heading should switch to the selected control's title"
        );
        app.query()
            .role(Role::HEADER)
            .label("Buttons")
            .assert_not_exists();
        app.query()
            .role(Role::SWITCH)
            .label("Wi-Fi")
            .assert_exists();
    }

    /// Visual acceptance for the drawer: the selected row's active indicator and
    /// the Stepper demo's controls, both reviewed by eye.
    #[ignore = "writes visual acceptance PNG files for direct image review"]
    #[waterui::test(theme = hydrolysis_m3::Material3::defaults(), viewport = (1100, 760))]
    fn catalog_drawer_and_stepper_render(ui: UiBuilder) {
        let (selected, groups_open) = new_state();
        let mut app: waterui_testing::OffscreenApp =
            ui.mount_offscreen(move || catalog(&selected, groups_open.clone()));
        app.query().role(Role::LIST_ITEM).label("Stepper").tap();
        assert!(
            app.query()
                .label_contains("Quantity")
                .wait_for_existence(Duration::from_secs(3)),
            "the Stepper demo should render before it is captured"
        );
        let _ = app.capture_snapshot("material3-preview", "gallery", "stepper-selected");
    }

    #[waterui::test(
        demo,
        theme = Material3::defaults(),
        viewport = (900, 600),
        offscreen
    )]
    fn catalog_buttons_demo_renders_non_blank_offscreen(app: &mut OffscreenApp) {
        app.query().label("Buttons").assert_exists();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.width(), 900);
        assert_eq!(snapshot.height(), 600);
        let blank = snapshot.analyze_blank();
        assert!(
            !blank.is_blank(),
            "offscreen Buttons demo capture should not be blank: {blank:?}"
        );
    }
}
