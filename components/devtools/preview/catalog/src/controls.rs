//! Controls: buttons, links, toggles, sliders, steppers, fields and progress.

use waterui::prelude::slider::slider;
use waterui::prelude::stepper::stepper;
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

/// Every control case on one screen, for the catalog's `app`.
pub(crate) fn overview() -> impl View {
    scroll(vstack((
        button_styles(),
        toggle_states(),
        slider_value(),
        stepper_value(),
        text_field_filled(),
        progress_styles(),
    )))
}

#[preview(component = waterui::catalog::button, variant = "styles")]
fn button_styles() -> impl View {
    vstack((
        button("Automatic").action(|| {}),
        button("Plain").plain().action(|| {}),
        button("Bordered").bordered().action(|| {}),
        button("Prominent").bordered_prominent().action(|| {}),
        button("保存").bordered().action(|| {}),
    ))
    .padding()
}

#[preview(component = waterui::catalog::link, variant = "basic")]
fn link_basic() -> impl View {
    link("WaterUI documentation", "https://waterui.dev").padding()
}

#[preview(component = waterui::catalog::toggle, variant = "states")]
fn toggle_states() -> impl View {
    vstack((
        toggle("Wi-Fi", &binding(true)),
        toggle("Bluetooth", &binding(false)),
        toggle("同意条款", &binding(true)).checkbox(),
    ))
    .padding()
}

#[preview(component = waterui::catalog::slider, variant = "value")]
fn slider_value() -> impl View {
    slider("Volume", &binding(0.6_f64))
        .range(0.0..=1.0)
        .padding()
}

#[preview(component = waterui::catalog::stepper, variant = "value")]
fn stepper_value() -> impl View {
    stepper("Quantity", &binding(3_i32)).range(0..=10).padding()
}

#[preview(component = waterui::catalog::text_field, variant = "filled")]
fn text_field_filled() -> impl View {
    vstack((
        field("Name", &binding::<Str>(Str::from("山田太郎"))),
        TextField::new("Email", &binding::<Str>(Str::new())).prompt("name@example.com"),
    ))
    .padding()
}

#[preview(component = waterui::catalog::progress, variant = "styles")]
fn progress_styles() -> impl View {
    vstack((
        progress(0.4).label("Downloading"),
        progress(0.7).circular(),
        loading(),
    ))
    .padding()
}
