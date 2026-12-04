//! Plain-text and styled tooltip metadata attached to views.

use waterui_core::metadata::MetadataKey;
use waterui_text::{IntoText, Text};

/// Metadata attaching a tooltip to a view.
///
/// Backends present the tooltip on pointer hover (and long-press or keyboard
/// focus where the platform's tooltip convention includes them) without
/// changing the wrapped view's layout. An empty resolved string suppresses
/// presentation.
#[derive(Debug, Clone)]
pub struct Tooltip {
    text: Text,
}

impl Tooltip {
    /// Creates tooltip metadata from `text` (`&str`, `String`, `Text`, or a
    /// reactive text signal).
    #[must_use]
    pub fn new(text: impl IntoText) -> Self {
        Self {
            text: text.into_text(),
        }
    }

    /// Returns the tooltip's [`Text`].
    #[must_use]
    pub const fn text(&self) -> &Text {
        &self.text
    }
}

impl MetadataKey for Tooltip {}
