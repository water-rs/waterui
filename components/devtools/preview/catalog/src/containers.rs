//! Containers, collections and surfaces.

use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

#[preview(component = waterui::catalog::label, variant = "title")]
fn label_title() -> impl View {
    vstack((
        label("Inbox"),
        label("收件箱"),
        label("受信トレイ"),
        label("받은편지함"),
    ))
    .padding()
}

#[preview(component = waterui::catalog::gradient, variant = "linear")]
fn gradient_linear() -> impl View {
    Gradient::linear(
        [
            Color::srgb(37, 99, 235).into(),
            Color::srgb(236, 72, 153).into(),
        ],
        UnitPoint::LEADING,
        UnitPoint::TRAILING,
    )
    .size(240.0, 80.0)
    .padding()
}

#[preview(component = waterui::catalog::stroked_shape, variant = "outline")]
fn stroked_shape_outline() -> impl View {
    Circle
        .stroke(Color::srgb(37, 99, 235), 3.0)
        .size(64.0, 64.0)
        .padding()
}

#[preview(component = waterui::catalog::badge, variant = "count")]
fn badge_count() -> impl View {
    hstack((text("Inbox").badge(3_u32), text("通知").badge(12_u32))).padding()
}

#[preview(component = waterui::catalog::card, variant = "content")]
fn card_content() -> impl View {
    vstack((card("Weekly report"), card("週報"))).padding()
}

#[preview(component = waterui::catalog::disclosure, variant = "collapsed")]
fn disclosure_collapsed() -> impl View {
    disclosure("Advanced settings", || text("Hidden content")).padding()
}

#[preview(component = waterui::catalog::picker, variant = "menu")]
fn picker_menu() -> impl View {
    let sizes = vec![
        PickerItem::new("S", text("Small")),
        PickerItem::new("M", text("Medium")),
        PickerItem::new("L", text("Large")),
    ];
    picker("Size", sizes, &binding("M")).padding()
}

#[preview(component = waterui::catalog::scroll, variant = "vertical")]
fn scroll_vertical() -> impl View {
    scroll(vstack(
        (1..=30)
            .map(|row| text(format!("Row {row}")))
            .collect::<Vec<_>>(),
    ))
}

#[preview(component = waterui::catalog::material_background, variant = "regular")]
fn material_background_regular() -> impl View {
    text("Material")
        .padding()
        .background(Material::Regular)
        .padding()
}

#[preview(component = waterui::catalog::floating, variant = "surface")]
fn floating_surface() -> impl View {
    text("Floating").padding().floating().padding()
}

#[preview(component = waterui::catalog::ignore_safe_area, variant = "all")]
fn ignore_safe_area_all() -> impl View {
    Color::srgb(37, 99, 235).ignore_safe_area(EdgeSet::ALL)
}

#[preview(component = waterui::catalog::mask, variant = "text")]
fn mask_text() -> impl View {
    Gradient::linear(
        [
            Color::srgb(37, 99, 235).into(),
            Color::srgb(236, 72, 153).into(),
        ],
        UnitPoint::LEADING,
        UnitPoint::TRAILING,
    )
    .mask(text("Gradient title").title())
    .size(260.0, 60.0)
    .padding()
}

#[preview(component = waterui::catalog::avatar, variant = "initials")]
fn avatar_initials() -> impl View {
    hstack((
        avatar("Grace Hopper"),
        avatar("王小明"),
        avatar("佐藤花子"),
        avatar("김민준"),
    ))
    .padding()
}

#[derive(Clone, Identifiable)]
struct City {
    #[id]
    name: &'static str,
    country: &'static str,
}

#[preview(component = waterui::catalog::table, variant = "columns")]
fn table_columns() -> impl View {
    Table::new(
        vec![
            City {
                name: "Lisbon",
                country: "Portugal",
            },
            City {
                name: "上海",
                country: "中国",
            },
            City {
                name: "大阪",
                country: "日本",
            },
            City {
                name: "부산",
                country: "대한민국",
            },
        ],
        (
            TableColumn::new("City", |city: &City| text(city.name)),
            TableColumn::new("Country", |city: &City| text(city.country)),
        ),
    )
}
