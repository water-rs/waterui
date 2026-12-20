//! The accessibility tree.
//!
//! This is the view hierarchy as `WaterUI` actually presents it — the same tree
//! assistive technology sees, and the same one `waterui-testing` asserts
//! against. A node missing a label here is missing it for a screen reader too,
//! which makes this pane an accessibility check as much as a layout one.

use waterui::prelude::*;
use waterui::reactive::collection::SignalCollection;
use waterui::theme::color::{Accent, MutedForeground};
use waterui::widget::condition::when;

use crate::model::{Model, TreeRow};

use super::parts;

/// The tree pane.
pub fn view(model: Model) -> impl View {
    let filter = Binding::container(Str::from(""));
    let empty = model.tree.map(|rows| rows.is_empty()).computed();
    let has_highlight = model.highlighted.map(|node| node.is_some()).computed();
    let clear_model = model.clone();

    vstack((
        vstack((
            hstack((
                parts::section_header(
                    "View tree",
                    "The accessibility tree, as assistive technology sees it. Select a row to highlight it in the target.",
                ),
                spacer(),
                when(has_highlight, move || {
                    let clear_model = clear_model.clone();
                    button("Clear highlight").action(move || {
                        clear_model.highlighted.set(None);
                    })
                }),
            ))
            .spacing(12.0),
            TextField::new("Filter by label or role", &filter)
                .hide_label()
                .prompt("Filter by label or role"),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(8.0)
        .padding_with(EdgeInsets::all(16.0)),
        Divider,
        when(empty, || {
            parts::empty_state("No tree yet. Open the tree channel, then interact with the target.")
        })
        .otherwise({
            let rows = rows(&model, &filter);
            let revealed = model.revealed;
            let highlighted = model.highlighted;
            move || {
                let revealed = revealed.clone();
                let highlighted_for_row = highlighted.clone();
                List::for_each(rows.clone(), move |row: TreeRow| {
                    let id = row.id();
                    let is_revealed = revealed
                        .clone()
                        .map(move |node| node == Some(id))
                        .computed();
                    let is_highlighted = highlighted_for_row
                        .clone()
                        .map(move |node| node == Some(id))
                        .computed();
                    row_view(row, is_revealed, is_highlighted)
                })
                .selection(&highlighted)
            }
        }),
    ))
    .alignment(HorizontalAlignment::Leading)
}

/// The rows to display, filtered reactively.
///
/// Filtering derives a new collection from the source and the query, so typing
/// updates the list without disturbing the connection or the tree itself.
fn rows(model: &Model, filter: &Binding<Str>) -> SignalCollection<Computed<Vec<TreeRow>>> {
    SignalCollection::new(
        model
            .tree
            .clone()
            .zip(filter)
            .map(|(rows, query)| {
                if query.is_empty() {
                    return rows;
                }
                let query = query.to_lowercase();
                rows.into_iter()
                    .filter(|row| {
                        // `SignalExt::contains` shadows the inherent `str`
                        // method here, so call it by path.
                        str::contains(&row.role().to_lowercase(), query.as_str())
                            || row.label().as_ref().is_some_and(|label| {
                                str::contains(&label.to_lowercase(), query.as_str())
                            })
                    })
                    .collect()
            })
            .computed(),
    )
}

/// One node: indented by depth, with its role, label, and geometry.
///
/// A node the application asked to inspect is marked, so that opening the
/// inspector on an element lands the eye on that element rather than on the
/// top of a long tree.
fn row_view(row: TreeRow, revealed: Computed<bool>, highlighted: Computed<bool>) -> impl View {
    let (_, depth, role, label, value, bounds, hidden, enabled) = row.into_parts();
    #[expect(
        clippy::cast_precision_loss,
        reason = "a view tree deep enough to lose f32 precision could not be rendered"
    )]
    let indent = (depth as f32) * 14.0;

    hstack((
        spacer().width(indent),
        vstack((
            hstack((
                text(role).subheadline().foreground(Accent),
                label_view(label),
                hidden_badge(hidden),
                revealed_badge(revealed),
                highlighted_badge(highlighted),
            ))
            .spacing(8.0),
            detail_view(value, bounds),
        ))
        .alignment(HorizontalAlignment::Leading)
        .spacing(2.0),
    ))
    .padding_with(EdgeInsets::new(6.0, 12.0, 6.0, 12.0))
    .opacity(if enabled { 1.0 } else { 0.55 })
}

fn highlighted_badge(highlighted: Computed<bool>) -> impl View {
    when(highlighted, || {
        text("highlighted").caption().foreground(Accent)
    })
}

/// A node without a label is called out rather than rendered as blank space —
/// an unlabelled control is invisible to a screen reader.
fn label_view(label: Option<Str>) -> impl View {
    label.map_or_else(
        || OneOf2::A(text("(no label)").caption().foreground(Orange)),
        |label| OneOf2::B(text(label)),
    )
}

/// Marks the node the application asked to inspect.
///
/// Reactive rather than baked in, so a second "inspect element" moves the mark
/// instead of rebuilding the tree.
fn revealed_badge(revealed: Computed<bool>) -> impl View {
    when(revealed, || text("inspected").caption().foreground(Accent))
}

fn hidden_badge(hidden: bool) -> impl View {
    hidden.then(|| text("hidden").caption().foreground(MutedForeground))
}

fn detail_view(value: Option<Str>, bounds: Option<Str>) -> impl View {
    let mut parts: Vec<Str> = Vec::new();
    if let Some(value) = value {
        parts.push(Str::from(format!("value {value}")));
    }
    if let Some(bounds) = bounds {
        parts.push(bounds);
    }
    (!parts.is_empty()).then(|| {
        text(Str::from(parts.join("   ")))
            .caption()
            .foreground(MutedForeground)
    })
}
