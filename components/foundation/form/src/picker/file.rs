//! File picker component configuration.

use alloc::vec::Vec;
// The native dialog hands back `std::path::PathBuf`, so the picker needs `std`
// linked as well as a target that has a dialog to present.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use alloc::{string::ToString, vec};
use nami::Binding;
use waterui_controls::label::{Label, LabelDisplayMode, LabelKind};
use waterui_controls::{Button, IntoLabel};
use waterui_core::View;
use waterui_url::Url;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use waterkit_dialog::FileDialog;

/// Configuration for a file picker component.
#[derive(Debug, Clone)]
pub struct FilePicker<L> {
    label: Label<L>,
    /// The selected file URLs.
    value: Binding<Vec<Url>>,
    /// The maximum number of files that can be selected.
    num: usize,
    /// Copy these files to the app's sandboxed storage.
    import: bool,
}

impl<L> FilePicker<L> {
    /// Select files with the given semantic label driving the picker button.
    ///
    /// Returns URLs that point to the original file locations unless
    /// [`Self::import`] is enabled.
    #[must_use]
    pub fn new<M, I: IntoLabel<M, Kind = L>>(label: I, value: &Binding<Vec<Url>>) -> Self {
        Self {
            label: label.into_label(),
            value: value.clone(),
            num: 1,
            import: false,
        }
    }

    /// Imports selected files into the app's sandboxed storage instead of
    /// returning URLs to their original locations.
    #[must_use]
    pub const fn import(mut self) -> Self {
        self.import = true;
        self
    }

    /// Set the maximum number of files that can be selected.
    ///
    /// One file can be selected by default.
    #[must_use]
    pub fn max_count(mut self, value: usize) -> Self {
        debug_assert!(value >= 1, "max_count must be at least 1");
        self.num = value;
        self
    }

    /// Sets the visual presentation mode of the picker label. The semantic
    /// identity is always retained for assistive technology.
    #[must_use]
    pub const fn label_style(mut self, mode: LabelDisplayMode) -> Self {
        self.label.set_display_mode(mode);
        self
    }

    /// Visually hides the picker label while preserving its semantic text for
    /// assistive technology.
    #[must_use]
    pub const fn hide_label(self) -> Self {
        self.label_style(LabelDisplayMode::Hidden)
    }
}

impl<L: LabelKind> View for FilePicker<L> {
    fn body(self, _env: &waterui_core::Environment) -> impl View {
        Button::new(self.label).action_async(move || {
            let value = self.value.clone();
            async move {
                #[cfg(all(
                    feature = "std",
                    not(target_arch = "wasm32")
                ))]
                {
                    let dialog = if self.import {
                        FileDialog::new().with_import_to_cache("waterui/file-picker-imports")
                    } else {
                        FileDialog::new()
                    };
                    let selected_paths: Option<Vec<std::path::PathBuf>> = match if self.num <= 1 {
                        dialog
                            .pick_single()
                            .await
                            .map(|path| path.map(|path| vec![path]))
                    } else {
                        dialog.pick_multiple().await
                    } {
                        Ok(paths) => paths,
                        Err(error) => {
                            tracing::warn!("FilePicker failed to present file dialog: {error}");
                            return;
                        }
                    };

                    let Some(selected_paths) = selected_paths else {
                        return;
                    };
                    if selected_paths.is_empty() {
                        tracing::error!(
                            "FilePicker dialog returned an empty selection; the selection is left unchanged"
                        );
                        return;
                    }

                    let mut urls = Vec::with_capacity(selected_paths.len());
                    for path in selected_paths.into_iter().take(self.num.max(1)) {
                        urls.push(Url::from_file_path_str(path.to_string_lossy().to_string()));
                    }
                    value.set(urls);
                }

                #[cfg(not(all(
                    feature = "std",
                    not(target_arch = "wasm32")
                )))]
                {
                    let _ = value;
                    tracing::error!(
                        "FilePicker native file dialog is unavailable on this target (import={}, max_count={}); the selection is left unchanged",
                        self.import, self.num
                    );
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use nami::Binding;
    use waterui_url::Url;

    use super::FilePicker;

    #[test]
    fn new_defaults_to_open_and_import_enables_sandbox_copy() {
        let files = Binding::container(Vec::<Url>::new());

        let opened = FilePicker::new("Select Files", &files);
        assert!(!opened.import);
        assert_eq!(opened.num, 1);

        let imported = FilePicker::new("Import Files", &files)
            .import()
            .max_count(3);
        assert!(imported.import);
        assert_eq!(imported.num, 3);
    }
}
