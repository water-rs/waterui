//! Dialogs, snackbars and date and colour pickers.

use std::collections::BTreeSet;

use waterui::dialog::{Dialog, DialogAction};
use waterui::form::picker::date::Date;
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

/// The `dialog` case `confirm`.
#[preview(component = waterui::catalog::dialog, variant = "confirm")]
pub fn dialog_confirm() -> impl View {
    text("Document")
        .dialog(
            Dialog::new(&binding(true), "Delete this file?")
                .message("You cannot undo this action.")
                .action(DialogAction::destructive("Delete", || {}))
                .action(DialogAction::cancel("Cancel", || {})),
        )
        .padding()
}

/// The `snackbar_host` case `host`.
#[preview(component = waterui::catalog::snackbar_host, variant = "host")]
pub fn snackbar_host_host() -> impl View {
    text("Content").padding().snackbar_host()
}

/// The `color_picker` case `accent`.
#[preview(component = waterui::catalog::color_picker, variant = "accent")]
pub fn color_picker_accent() -> impl View {
    ColorPicker::new("Accent", &binding(Color::srgb(37, 99, 235))).padding()
}

fn day(year: i16, month: i8, day: i8) -> Date {
    Date::new(year, month, day).expect("catalog dates are valid")
}

/// The `date_picker` case `date`.
#[preview(component = waterui::catalog::date_picker, variant = "date")]
pub fn date_picker_date() -> impl View {
    DatePicker::new("Departure", &binding::<Date>(day(2025, 6, 15))).padding()
}

/// The `calendar` case `month`.
#[preview(component = waterui::catalog::calendar, variant = "month")]
pub fn calendar_month() -> impl View {
    Calendar::new("Trip date", &binding::<Date>(day(2025, 6, 15))).padding()
}

/// The `multi_date_picker` case `selected`.
#[preview(component = waterui::catalog::multi_date_picker, variant = "selected")]
pub fn multi_date_picker_selected() -> impl View {
    MultiDatePicker::new(
        "Available dates",
        &binding::<BTreeSet<Date>>(BTreeSet::from([
            day(2025, 6, 3),
            day(2025, 6, 7),
            day(2025, 6, 24),
        ])),
    )
    .padding()
}
