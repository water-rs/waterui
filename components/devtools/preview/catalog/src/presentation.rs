//! Dialogs, snackbars and date and colour pickers.

use waterui::dialog::{Dialog, DialogAction};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;

#[preview(component = waterui::catalog::dialog, variant = "confirm")]
fn dialog_confirm() -> impl View {
    text("Document")
        .dialog(
            Dialog::new(&binding(true), "Delete this file?")
                .action(DialogAction::new("Delete", || {}))
                .action(DialogAction::cancel("Cancel", || {})),
        )
        .padding()
}

#[preview(component = waterui::catalog::snackbar_host, variant = "host")]
fn snackbar_host_host() -> impl View {
    text("Content").padding().snackbar_host()
}

#[preview(component = waterui::catalog::color_picker, variant = "accent")]
fn color_picker_accent() -> impl View {
    ColorPicker::new("Accent", &binding(Color::srgb(37, 99, 235))).padding()
}
