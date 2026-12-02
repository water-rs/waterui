//! First accessibility-semantics coverage for the Material icon set.

use waterui::ViewExt as _;
use waterui::accessibility::AccessibilityRole;
use waterui_testing::{Role, SemanticApp};

fn search_icon_view() -> impl waterui::View {
    waterui_icons_material_icon::magnify()
        .a11y_role(AccessibilityRole::Image)
        .a11y_label("Search")
}

#[waterui::test(search_icon_view)]
fn material_icon_exposes_accessibility_image(app: &mut SemanticApp) {
    app.query()
        .role(Role::IMAGE)
        .label("Search")
        .assert_exists();
}

fn unnamed_delete_icon_view() -> impl waterui::View {
    waterui_icons_material_icon::delete()
}

#[waterui::test(unnamed_delete_icon_view)]
fn unnamed_material_icon_is_decorative(app: &mut SemanticApp) {
    app.query().role(Role::IMAGE).assert_not_exists();
    app.query().label("delete").assert_not_exists();
}

fn labeled_delete_icon_view() -> impl waterui::View {
    waterui_icons_material_icon::delete().a11y_label("Remove draft")
}

#[waterui::test(labeled_delete_icon_view)]
fn labeled_material_icon_exposes_single_image_node(app: &mut SemanticApp) {
    assert_eq!(
        app.query()
            .role(Role::IMAGE)
            .label("Remove draft")
            .all()
            .len(),
        1
    );
    app.query().label("delete").assert_not_exists();
}

fn hidden_delete_icon_view() -> impl waterui::View {
    waterui_icons_material_icon::delete()
        .a11y_label("Remove draft")
        .a11y_hidden(true)
}

#[waterui::test(hidden_delete_icon_view)]
fn hidden_material_icon_is_absent(app: &mut SemanticApp) {
    app.query().role(Role::IMAGE).assert_not_exists();
    app.query().label("Remove draft").assert_not_exists();
}

fn delete_button_with_material_icon() -> impl waterui::View {
    waterui::component::button(
        waterui::component::label("Delete").icon(waterui_icons_material_icon::delete()),
    )
    .action(|| {})
}

#[waterui::test(delete_button_with_material_icon)]
fn button_with_material_icon_announces_only_control_label(app: &mut SemanticApp) {
    assert_eq!(
        app.query().role(Role::BUTTON).label("Delete").all().len(),
        1
    );
    app.query().role(Role::IMAGE).assert_not_exists();
    app.query().label("delete").assert_not_exists();
}

fn rtl_material_arrow_left_view() -> impl waterui::View {
    waterui::env::with(
        waterui_icons_material_icon::arrow_left().a11y_label("Back"),
        waterui::prelude::LayoutDirection::RightToLeft,
    )
}

#[waterui::test(rtl_material_arrow_left_view)]
fn rtl_material_directional_icon_keeps_accessibility_semantics(app: &mut SemanticApp) {
    assert_eq!(app.query().role(Role::IMAGE).label("Back").all().len(), 1);
    app.query().label("arrow-left").assert_not_exists();
}

#[waterui::test(theme = waterui_testing::TestStyle::new(), viewport = (48, 48))]
fn material_directional_default_mirrors_in_rtl_and_non_directional_does_not(
    ui: waterui_testing::UiBuilder,
) {
    use core::time::Duration;
    use waterui::Binding;
    use waterui::graphics::color::Color;
    use waterui::prelude::LayoutDirection;

    let arrow_ltr = ui
        .clone()
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::arrow_left().foreground(Color::red()),
                LayoutDirection::LeftToRight,
            )
        })
        .snapshot();

    let arrow_rtl = ui
        .clone()
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::arrow_left().foreground(Color::red()),
                LayoutDirection::RightToLeft,
            )
        })
        .snapshot();
    assert_ne!(
        arrow_rtl.rgba8(),
        arrow_ltr.rgba8(),
        "material arrow_left() must mirror by default under RTL"
    );

    let mirror = Binding::bool(false);
    let mirror_for_view = mirror.clone();
    let mut arrow_override_app = ui.clone().mount_offscreen(move || {
        waterui::env::with(
            waterui_icons_material_icon::arrow_left()
                .auto_mirror(mirror_for_view.clone())
                .foreground(Color::red()),
            LayoutDirection::RightToLeft,
        )
    });
    assert_eq!(
        arrow_override_app.snapshot().rgba8(),
        arrow_ltr.rgba8(),
        ".auto_mirror(false) must keep material arrow_left() unmirrored in RTL"
    );

    mirror.set(true);
    arrow_override_app.pump_for(Duration::from_millis(50));
    assert_eq!(
        arrow_override_app.snapshot().rgba8(),
        arrow_rtl.rgba8(),
        "reactive Binding<bool> true must mirror material arrow_left() in RTL"
    );

    let home_ltr = ui
        .clone()
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::home().foreground(Color::red()),
                LayoutDirection::LeftToRight,
            )
        })
        .snapshot();
    let home_rtl = ui
        .clone()
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::home().foreground(Color::red()),
                LayoutDirection::RightToLeft,
            )
        })
        .snapshot();
    assert_eq!(
        home_rtl.rgba8(),
        home_ltr.rgba8(),
        "non-directional material home() must not mirror in RTL"
    );

    let angle_ltr = ui
        .clone()
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::angle_right().foreground(Color::red()),
                LayoutDirection::LeftToRight,
            )
        })
        .snapshot();
    let angle_rtl = ui
        .mount_offscreen(|| {
            waterui::env::with(
                waterui_icons_material_icon::angle_right().foreground(Color::red()),
                LayoutDirection::RightToLeft,
            )
        })
        .snapshot();
    assert_eq!(
        angle_rtl.rgba8(),
        angle_ltr.rgba8(),
        "material angle_right() (90-degree angle) must not mirror in RTL"
    );
}
