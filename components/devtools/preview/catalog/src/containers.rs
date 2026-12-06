//! Containers, collections and surfaces.

use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

/// The `label` case `title`.
#[preview(component = waterui::catalog::label, variant = "title")]
pub fn label_title() -> impl View {
    vstack((
        label("Inbox"),
        label("收件箱"),
        label("受信トレイ"),
        label("받은편지함"),
    ))
    .padding()
}

/// The `gradient` case `linear`.
#[preview(component = waterui::catalog::gradient, variant = "linear")]
pub fn gradient_linear() -> impl View {
    Gradient::linear(
        [Color::srgb(37, 99, 235), Color::srgb(236, 72, 153)],
        UnitPoint::LEADING,
        UnitPoint::TRAILING,
    )
    .size(240.0, 80.0)
    .padding()
}

/// The `stroked_shape` case `outline`.
#[preview(component = waterui::catalog::stroked_shape, variant = "outline")]
pub fn stroked_shape_outline() -> impl View {
    Circle
        .stroke(Color::srgb(37, 99, 235), 3.0)
        .size(64.0, 64.0)
        .padding()
}

/// The `badge` case `count`.
#[preview(component = waterui::catalog::badge, variant = "count")]
pub fn badge_count() -> impl View {
    hstack((text("Inbox").badge(3_u32), text("通知").badge(12_u32))).padding()
}

/// The `card` case `content`.
#[preview(component = waterui::catalog::card, variant = "content")]
pub fn card_content() -> impl View {
    vstack((card("Weekly report"), card("週報"))).padding()
}

/// The `disclosure` case `collapsed`.
#[preview(component = waterui::catalog::disclosure, variant = "collapsed")]
pub fn disclosure_collapsed() -> impl View {
    disclosure("Advanced settings", || text("Hidden content")).padding()
}

fn sizes() -> Vec<PickerItem<&'static str>> {
    vec![
        PickerItem::new("S", text("Small")),
        PickerItem::new("M", text("Medium")),
        PickerItem::new("L", text("Large")),
    ]
}

/// The `picker` case `menu`.
#[preview(component = waterui::catalog::picker, variant = "menu")]
pub fn picker_menu() -> impl View {
    picker("Size", sizes(), &binding("M")).menu().padding()
}

/// The `picker` case `segmented`.
#[preview(component = waterui::catalog::picker, variant = "segmented")]
pub fn picker_segmented() -> impl View {
    picker("Size", sizes(), &binding("M")).segmented().padding()
}

/// The `picker` case `radio`.
#[preview(component = waterui::catalog::picker, variant = "radio")]
pub fn picker_radio() -> impl View {
    picker("Size", sizes(), &binding("M")).radio().padding()
}

/// The `picker` case `wheel`.
#[preview(component = waterui::catalog::picker, variant = "wheel")]
pub fn picker_wheel() -> impl View {
    picker("Size", sizes(), &binding("M")).wheel().padding()
}

/// The `scroll` case `vertical`.
#[preview(component = waterui::catalog::scroll, variant = "vertical")]
pub fn scroll_vertical() -> impl View {
    scroll(vstack(
        (1..=30)
            .map(|row| text(format!("Row {row}")))
            .collect::<Vec<_>>(),
    ))
}

/// The `material_background` case `regular`.
#[preview(component = waterui::catalog::material_background, variant = "regular")]
pub fn material_background_regular() -> impl View {
    text("Material")
        .padding()
        .background(Material::Regular)
        .padding()
}

/// The `floating` case `surface`.
#[preview(component = waterui::catalog::floating, variant = "surface")]
pub fn floating_surface() -> impl View {
    text("Floating").padding().floating().padding()
}

/// The `ignore_safe_area` case `all`.
#[preview(component = waterui::catalog::ignore_safe_area, variant = "all")]
pub fn ignore_safe_area_all() -> impl View {
    Color::srgb(37, 99, 235).ignore_safe_area(EdgeSet::ALL)
}

/// The `mask` case `text`.
#[preview(component = waterui::catalog::mask, variant = "text")]
pub fn mask_text() -> impl View {
    Gradient::linear(
        [Color::srgb(37, 99, 235), Color::srgb(236, 72, 153)],
        UnitPoint::LEADING,
        UnitPoint::TRAILING,
    )
    .mask(text("Gradient title").title())
    .size(260.0, 60.0)
    .padding()
}

/// The `avatar` case `initials`.
#[preview(component = waterui::catalog::avatar, variant = "initials")]
pub fn avatar_initials() -> impl View {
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

/// The `table` case `columns`.
#[preview(component = waterui::catalog::table, variant = "columns")]
pub fn table_columns() -> impl View {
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
