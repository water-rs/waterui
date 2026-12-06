//! Navigation, paging, splits, menus, presentations and secure input.

use waterui::form::secure::Secure;
use waterui::metadata::anchored_overlay::AnchoredOverlay;
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

/// The `secure_field` case `filled`.
#[preview(component = waterui::catalog::secure_field, variant = "filled")]
pub fn secure_field_filled() -> impl View {
    SecureField::new(
        "Password",
        &binding(Secure::new(String::from("correct horse"))),
    )
    .padding()
}

/// The `menu` case `items`.
#[preview(component = waterui::catalog::menu, variant = "items")]
pub fn menu_items() -> impl View {
    Menu::new("Options", ("Copy".action(|| {}), "Paste".action(|| {}))).padding()
}

/// The `pager` case `pages`.
#[preview(component = waterui::catalog::pager, variant = "pages")]
pub fn pager_pages() -> impl View {
    Pager::new(
        &binding(1_i32),
        (
            text("Welcome").tag(0_i32),
            text("ようこそ").tag(1_i32),
            text("환영합니다").tag(2_i32),
        ),
    )
}

/// The `resizable_split` case `horizontal`.
#[preview(component = waterui::catalog::resizable_split, variant = "horizontal")]
pub fn resizable_split_horizontal() -> impl View {
    ResizableSplit::horizontal(
        &binding(0.35_f32),
        (
            SplitPane::new(text("Sidebar")).min_size(120.0),
            SplitPane::new(text("Editor")).min_size(160.0),
        ),
    )
}

#[derive(Clone, Identifiable)]
struct Fruit {
    #[id]
    id: u32,
    name: &'static str,
}

/// The `list` case `rows`.
#[preview(component = waterui::catalog::list, variant = "rows")]
pub fn list_rows() -> impl View {
    List::for_each(
        BindingList::from(vec![
            Fruit {
                id: 1,
                name: "Apples",
            },
            Fruit {
                id: 2,
                name: "りんご",
            },
            Fruit {
                id: 3,
                name: "사과",
            },
        ]),
        |fruit: Fruit| text(fruit.name),
    )
}

/// The `navigation_stack` case `root`.
#[preview(component = waterui::catalog::navigation_stack, variant = "root")]
pub fn navigation_stack_root() -> impl View {
    NavigationStack::new(NavigationView::new("Settings", text("General")))
}

/// The `tabs` case `three`.
#[preview(component = waterui::catalog::tabs, variant = "three")]
pub fn tabs_three() -> impl View {
    Tabs::new(
        &binding(0_i32),
        (
            Tab::new(label("Inbox"), || text("Inbox")).tag(0_i32),
            Tab::new(label("Library"), || text("Library")).tag(1_i32),
            Tab::new(label("Settings"), || text("Settings")).tag(2_i32),
        ),
    )
}

/// The `glass_background` case `regular`.
#[preview(component = waterui::catalog::glass_background, variant = "regular")]
pub fn glass_background_regular() -> impl View {
    text("Glass")
        .padding()
        .background(Glass::regular())
        .padding()
}

/// The `sheet` case `presented`.
#[preview(component = waterui::catalog::sheet, variant = "presented")]
pub fn sheet_presented() -> impl View {
    text("Behind the sheet").sheet(Sheet::new(&binding(true), || text("Sheet content")))
}

/// The `anchored_overlay` case `popover`.
#[preview(component = waterui::catalog::anchored_overlay, variant = "popover")]
pub fn anchored_overlay_popover() -> impl View {
    button("Options")
        .action(|| {})
        .anchored_overlay(AnchoredOverlay::new(&binding(true), || text("Popover")))
        .padding()
}

/// The `fixed_container` case `stacks`.
#[preview(component = waterui::catalog::fixed_container, variant = "stacks")]
pub fn fixed_container_stacks() -> impl View {
    vstack((
        hstack((text("Leading"), text("Center"), text("Trailing"))),
        zstack((Color::srgb(37, 99, 235).size(80.0, 40.0), text("On top"))),
    ))
    .padding()
}

/// The `list_row` case `label-value`.
#[preview(component = waterui::catalog::list_row, variant = "label-value")]
pub fn list_row_label_value() -> impl View {
    List::content((
        waterui::component::list::row("Storage", "128 GB"),
        waterui::component::list::row("容量", "64 GB"),
    ))
}

/// The `navigation_view` case `titled`.
#[preview(component = waterui::catalog::navigation_view, variant = "titled")]
pub fn navigation_view_titled() -> impl View {
    NavigationView::new("Settings", text("General"))
}

/// The `material_group` case `grouped`.
#[preview(component = waterui::catalog::material_group, variant = "grouped")]
pub fn material_group_grouped() -> impl View {
    hstack((
        text("One").padding().background(Material::Regular),
        text("Two").padding().background(Material::Regular),
    ))
    .material_group()
    .padding()
}

/// The `dynamic_range` case `standard`.
#[preview(component = waterui::catalog::dynamic_range, variant = "standard")]
pub fn dynamic_range_standard() -> impl View {
    Color::srgb(255, 255, 255)
        .size(80.0, 40.0)
        .dynamic_range(DynamicRange::Standard)
        .padding()
}

/// The `lazy_container` case `for-each`.
#[preview(component = waterui::catalog::lazy_container, variant = "for-each")]
pub fn lazy_container_for_each() -> impl View {
    scroll(waterui::layout::LazyContainer::new(
        waterui::layout::stack::VStackLayout::default(),
        ForEach::new(
            vec![
                Fruit {
                    id: 1,
                    name: "Apples",
                },
                Fruit {
                    id: 2,
                    name: "りんご",
                },
                Fruit {
                    id: 3,
                    name: "사과",
                },
            ],
            |fruit: Fruit| text(fruit.name),
        ),
    ))
}

/// The `filtered` case `blur`.
#[preview(component = waterui::catalog::filtered, variant = "blur")]
pub fn filtered_blur() -> impl View {
    text("Blurred").title().blur(3.0).padding()
}

/// The `navigation_split` case `sidebar-detail`.
#[preview(component = waterui::catalog::navigation_split, variant = "sidebar-detail")]
pub fn navigation_split_sidebar_detail() -> impl View {
    NavigationSplitView::new(
        &binding(Some(1_i32)),
        || text("Sidebar"),
        |item: i32| NavigationView::new("Detail", text(format!("Item {item}"))),
    )
}
