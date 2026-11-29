//! Pointer and Apple Pencil hover tooltips on `UIKit` (`UIToolTipInteraction`).

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_ui_kit::{UIInteraction, UIToolTipInteraction, UIView};

/// A [`UIToolTipInteraction`] installed on a `UIView`, kept alive for the
/// lifetime of its leaf.
#[derive(Debug)]
pub struct ToolTipInteraction {
    interaction: Retained<UIToolTipInteraction>,
}

impl ToolTipInteraction {
    /// Installs a disabled tooltip interaction on `view`. Call [`Self::set`] to
    /// supply or clear its text.
    #[must_use]
    pub fn install(view: &UIView) -> Self {
        let mtm = MainThreadMarker::from(view);
        let interaction = UIToolTipInteraction::new(mtm);
        interaction.setEnabled(false);
        view.addInteraction(ProtocolObject::from_ref(&*interaction));
        Self { interaction }
    }

    /// Updates the tooltip text, disabling the interaction when `tooltip` is
    /// `None` or empty.
    pub fn set(&self, tooltip: Option<&str>) {
        match tooltip.filter(|s| !s.is_empty()) {
            Some(text) => {
                let ns = NSString::from_str(text);
                self.interaction.setDefaultToolTip(Some(&ns));
                self.interaction.setEnabled(true);
            }
            None => {
                self.interaction.setDefaultToolTip(None);
                self.interaction.setEnabled(false);
            }
        }
    }
}
