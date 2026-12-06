//! Controls: buttons, links, toggles, sliders, steppers, fields and progress.

use waterui::prelude::slider::slider;
use waterui::prelude::stepper::stepper;
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

/// Every control case on one screen, for the catalog's `app`.
pub fn overview() -> impl View {
    scroll(vstack((
        button_styles(),
        toggle_states(),
        slider_value(),
        stepper_value(),
        text_field_filled(),
        progress_styles(),
    )))
}

/// The `button` case `styles`.
#[preview(component = waterui::catalog::button, variant = "styles")]
pub fn button_styles() -> impl View {
    vstack((
        button("Automatic").action(|| {}),
        button("Plain").plain().action(|| {}),
        button("Bordered").bordered().action(|| {}),
        button("Prominent").bordered_prominent().action(|| {}),
        button("保存").bordered().action(|| {}),
    ))
    .padding()
}

/// The `link` case `basic`.
#[preview(component = waterui::catalog::link, variant = "basic")]
pub fn link_basic() -> impl View {
    link("WaterUI documentation", "https://waterui.dev").padding()
}

/// The `toggle` case `states`.
#[preview(component = waterui::catalog::toggle, variant = "states")]
pub fn toggle_states() -> impl View {
    vstack((
        toggle("Wi-Fi", &binding(true)),
        toggle("Bluetooth", &binding(false)),
        toggle("同意条款", &binding(true)).checkbox(),
    ))
    .padding()
}

/// The `slider` case `value`.
#[preview(component = waterui::catalog::slider, variant = "value")]
pub fn slider_value() -> impl View {
    slider("Volume", &binding(0.6_f64))
        .range(0.0..=1.0)
        .padding()
}

/// The `stepper` case `value`.
#[preview(component = waterui::catalog::stepper, variant = "value")]
pub fn stepper_value() -> impl View {
    stepper("Quantity", &binding(3_i32)).range(0..=10).padding()
}

/// The `text_field` case `filled`.
#[preview(component = waterui::catalog::text_field, variant = "filled")]
pub fn text_field_filled() -> impl View {
    vstack((
        field("Name", &binding::<Str>(Str::from("山田太郎"))),
        TextField::new("Email", &binding::<Str>(Str::new())).prompt("name@example.com"),
    ))
    .padding()
}

/// The `progress` case `styles`.
#[preview(component = waterui::catalog::progress, variant = "styles")]
pub fn progress_styles() -> impl View {
    vstack((
        progress(0.4).label("Downloading"),
        progress(0.7).circular(),
        loading(),
    ))
    .padding()
}

/// The `button` case `sizes`.
#[preview(component = waterui::catalog::button, variant = "sizes")]
pub fn button_sizes() -> impl View {
    vstack((
        button("Extra small")
            .size(ControlSize::ExtraSmall)
            .bordered()
            .action(|| {}),
        button("Small")
            .size(ControlSize::Small)
            .bordered()
            .action(|| {}),
        button("Large")
            .size(ControlSize::Large)
            .bordered()
            .action(|| {}),
        button("Extra large")
            .size(ControlSize::ExtraLarge)
            .bordered()
            .action(|| {}),
    ))
    .padding()
}

/// The `button` case `disabled`.
#[preview(component = waterui::catalog::button, variant = "disabled")]
pub fn button_disabled() -> impl View {
    vstack((
        button("Bordered").bordered().action(|| {}).disabled(true),
        button("Prominent")
            .bordered_prominent()
            .action(|| {})
            .disabled(true),
    ))
    .padding()
}

/// The `text_field` case `multiline`.
#[preview(component = waterui::catalog::text_field, variant = "multiline")]
pub fn text_field_multiline() -> impl View {
    TextField::new(
        "Notes",
        &binding::<Str>(Str::from("First line\n第二行\n三行目\n넷째 줄")),
    )
    .line_limit(None::<core::num::NonZeroUsize>)
    .padding()
}
