//! Standalone `#[preview]` entry points for the Inspector shell and each pane.

use waterui::env::with;
use waterui::prelude::*;
use waterui::preview;

use crate::model::Section;
use crate::{connection, preview_model, ui};

fn preview_pane(section: Section) -> impl View {
    let (sender, receiver) = connection::subscription_channel();
    // Hold the receiver in the subtree environment so UI subscription updates
    // never hit a closed channel during interactive preview review.
    with(ui::pane(section, preview_model(), sender), receiver)
}

/// Full Inspector split-view shell populated with [`preview_model`].
#[preview]
pub fn inspector() -> impl View {
    let (sender, receiver) = connection::subscription_channel();
    with(ui::inspector(preview_model(), sender), receiver)
}

/// Standalone preview of the Overview pane.
#[preview]
pub fn overview() -> impl View {
    preview_pane(Section::Overview)
}

/// Standalone preview of the Frames pane.
#[preview]
pub fn frames() -> impl View {
    preview_pane(Section::Frames)
}

/// Standalone preview of the View tree pane.
#[preview]
pub fn tree() -> impl View {
    preview_pane(Section::Tree)
}

/// Standalone preview of the Accessibility audit pane.
#[preview]
pub fn audit() -> impl View {
    preview_pane(Section::Audit)
}

/// Standalone preview of the Tasks pane.
#[preview]
pub fn tasks() -> impl View {
    preview_pane(Section::Tasks)
}

/// Standalone preview of the Logs pane.
#[preview]
pub fn logs() -> impl View {
    preview_pane(Section::Logs)
}

/// Standalone preview of the Signals pane.
#[preview]
pub fn signals() -> impl View {
    preview_pane(Section::Signals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_entries_build_for_inspector_and_every_pane() {
        let env = Environment::new();
        let _ = inspector().body(&env);
        let _ = overview().body(&env);
        let _ = frames().body(&env);
        let _ = tree().body(&env);
        let _ = audit().body(&env);
        let _ = tasks().body(&env);
        let _ = logs().body(&env);
        let _ = signals().body(&env);
        assert_eq!(Section::ALL.len(), 7);
    }
}
