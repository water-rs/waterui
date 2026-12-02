//! Large-data List example.
//!
//! This example exercises the behavior that distinguishes `List` from a
//! regular stack: lazy row realization, indexed jumps, deletion, and moving.

use waterui::app::{App, Windows};
use waterui::component::list::{List, ListDelete, ListMove};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;
use waterui::theme::color::Foreground;

const DATASET_SIZE: usize = 100_000;

#[derive(Clone, Copy, PartialEq, Eq, Identifiable)]
struct Record {
    #[id]
    id: u64,
}

#[state]
#[derive(Clone)]
struct DemoState {
    records: BindingList<Record>,
    editing: Binding<bool>,
    scroll: ScrollController<u64>,
}

impl DemoState {
    fn new() -> Self {
        let records = (0..DATASET_SIZE)
            .map(|index| Record { id: index as u64 })
            .collect::<Vec<_>>();
        Self {
            records: BindingList::from(records),
            editing: binding(false),
            scroll: ScrollController::new(0),
        }
    }
}

fn record_row(record: Record) -> impl View {
    vstack((
        text(text!("Record #{id:06}", id = record.id))
            .subheadline()
            .foreground(Foreground),
        text("Materialized only while this row is visible")
            .caption()
            .muted(),
    ))
    .leading()
    .padding_with(EdgeInsets::vertical(10.0).with_horizontal(16.0))
}

fn delete_record(ListDelete(id): ListDelete<u64>, mut state: DemoState) {
    if let Some(index) = state.records.position(&id) {
        let _ = state.records.remove(index);
    }
}

fn move_record(ListMove(movement): ListMove<u64>, mut state: DemoState) {
    state.records.move_item(movement.from(), movement.to());
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the button action extracts DemoState by value, as the Handler contract requires"
)]
fn scroll_top(state: DemoState) {
    if let Some(first) = state.records.id(0) {
        state.scroll.animate_to(first, Animation::default());
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the button action extracts DemoState by value, as the Handler contract requires"
)]
fn scroll_middle(state: DemoState) {
    if let Some(middle) = state.records.id(state.records.len() / 2) {
        state.scroll.animate_to(middle, Animation::default());
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the button action extracts DemoState by value, as the Handler contract requires"
)]
fn scroll_last(state: DemoState) {
    if let Some(last_index) = state.records.len().checked_sub(1)
        && let Some(last) = state.records.id(last_index)
    {
        state.scroll.animate_to(last, Animation::default());
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the button action extracts DemoState by value, as the Handler contract requires"
)]
fn toggle_editing(state: DemoState) {
    state.editing.toggle();
}

fn content(state: &DemoState) -> impl View + use<> {
    let edit_label = state.editing.select("Done", "Edit");
    let list = List::for_each(state.records.clone(), record_row)
        .editing(state.editing.clone())
        .on_delete(delete_record)
        .on_move(move_record)
        .scroll_controller(&state.scroll);

    vstack((
        vstack((
            text("100,000-row lazy List").title(),
            text!(
                "{remaining} active rows",
                remaining = state.records.len_signal()
            )
            .subheadline()
            .muted(),
            hstack((
                button("Top").bordered().action(scroll_top),
                button("Middle").bordered().action(scroll_middle),
                button("Last").bordered().action(scroll_last),
                button(text!("{edit_label}"))
                    .bordered_prominent()
                    .action(toggle_editing),
            ))
            .spacing(8.0),
            text(
                "Animated jumps and the draggable scrollbar keep only viewport rows materialized.",
            )
            .caption()
            .muted(),
        ))
        .leading()
        .spacing(8.0)
        .padding(),
        Divider,
        list,
    ))
    .state(state)
}

/// The large-data list demo: a 100,000-row lazy list with jumps and editing.
#[preview]
pub fn demo() -> impl View {
    content(&DemoState::new())
}

/// Builds the example app, showing the large-data list demo.
#[must_use]
pub fn app(env: Environment) -> App<impl Windows> {
    let state = DemoState::new();
    App::new(env).window(Window::new("", move || content(&state)))
}

#[cfg(test)]
mod bench {
    use waterui_testing::PerfApp;

    use super::demo;

    // Scrolling a lazy list realizes and recycles rows without structural
    // frame rebuilds (observed 0/840 rebuilt frames in a full local run); the
    // rebuild-ratio budget guards that invariant.
    #[waterui::bench(
        demo,
        theme = hydrolysis_m3::Material3::defaults(),
        viewport = (390, 844),
        max_rebuild_ratio = 0.1,
    )]
    fn list_wheel_scroll(perf: &mut PerfApp) {
        perf.measure("wheel-scroll", |run| {
            // A continuous wheel scroll over the lazy list: every frame
            // advances the viewport, realizing and recycling rows.
            run.scroll_at(195.0, 600.0, 0.0, -24.0, false);
        });
    }
}
