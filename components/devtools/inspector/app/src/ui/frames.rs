//! The frame timeline.
//!
//! One line per frame's wall time against the frame budget, paired with a
//! selectable frame history and per-view layout cost ranking so a developer
//! can see both which stage and which view subtree consumed the budget.

use waterui::component::list::List;
use waterui::prelude::*;
use waterui::reactive::collection::SignalCollection;
use waterui::theme::color::MutedForeground;
use waterui::widget::condition::when;
use waterui_chart::{DataPoint, LineChart};
use waterui_inspector_protocol::{FrameKind, FrameSample};

use crate::model::{FrameRow, Model, ViewCostRow};

use super::parts;

/// The frames pane.
pub fn view(model: Model) -> impl View {
    let has_frames = model.frames_seen.gt(0);

    vstack((
        parts::section_header(
            "Frame timeline",
            "Wall time per frame, newest at the right. Select a frame to inspect its per-view layout cost.",
        ),
        when(has_frames, {
            move || {
                let model = model.clone();
                let displayed = model
                    .frames
                    .clone()
                    .zip(&model.selected_frame)
                    .map(|(frames, selected)| Model::resolve_selected_frame(&frames, selected))
                    .computed();

                vstack((
                    frame_header(&displayed, &model.selected_frame),
                    breakdown(&displayed),
                    Divider,
                    chart(model.frame_series),
                    Divider,
                    view_cost_section(&displayed),
                    Divider,
                    recent_frames_section(model.frames, &model.selected_frame),
                ))
                .spacing(16.0)
            }
        })
        .otherwise(|| {
            parts::empty_state("No frames yet. The target draws only when something changes.")
        }),
        spacer(),
    ))
    .alignment(HorizontalAlignment::Leading)
    .spacing(16.0)
    .padding_with(EdgeInsets::all(20.0))
}

fn frame_header(
    displayed: &Computed<Option<FrameRow>>,
    selected_frame: &Binding<Option<u64>>,
) -> impl View + use<> {
    let title = displayed
        .clone()
        .map(|row| {
            row.map_or_else(
                || Str::from("No frame selected"),
                |row| Str::from(format!("Frame #{}", row.id())),
            )
        })
        .computed();
    let is_pinned = selected_frame.map(|selected| selected.is_some()).computed();
    let clear_selection = selected_frame.clone();

    hstack((
        text(title).subheadline().bold(true),
        spacer(),
        when(is_pinned, move || {
            let clear_selection = clear_selection.clone();
            button("Follow latest").action(move || clear_selection.set(None))
        })
        .otherwise(|| ()),
    ))
    .spacing(12.0)
}

fn chart(frame_series: Binding<Vec<DataPoint>>) -> impl View {
    LineChart::new(frame_series)
        .line_width(1.5)
        .fill(0.15)
        .height(180.0)
}

/// What the displayed frame actually spent its time on.
fn breakdown(displayed: &Computed<Option<FrameRow>>) -> impl View + use<> {
    vstack((
        hstack((
            parts::metric(
                "Kind",
                field(displayed, |sample| Str::from(sample.kind.name())),
            ),
            parts::metric(
                "Total",
                field(displayed, |sample| {
                    parts::format_us(u64::from(sample.total_us))
                }),
            ),
            parts::metric(
                "Budget",
                field(displayed, |sample| {
                    sample.budget_usage().map_or_else(
                        || Str::from("—"),
                        |usage| Str::from(format!("{:.0}%", usage * 100.0)),
                    )
                }),
            ),
            spacer(),
        ))
        .spacing(32.0),
        hstack((
            parts::metric(
                "Layout",
                field(displayed, |sample| {
                    parts::format_us(u64::from(sample.layout_us))
                }),
            ),
            parts::metric(
                "Encode",
                field(displayed, |sample| {
                    parts::format_us(u64::from(sample.encode_us))
                }),
            ),
            parts::metric(
                "Present",
                field(displayed, |sample| {
                    parts::format_us(u64::from(sample.present_us))
                }),
            ),
            spacer(),
        ))
        .spacing(32.0),
        hstack((
            parts::metric(
                "Layers",
                field(displayed, |sample| Str::from(sample.layers.to_string())),
            ),
            parts::metric(
                "Clip depth",
                field(displayed, |sample| Str::from(sample.clip_depth.to_string())),
            ),
            parts::metric(
                "Refresh",
                field(displayed, |sample| {
                    Str::from(format!("{:.0} Hz", sample.refresh_hz))
                }),
            ),
            spacer(),
        ))
        .spacing(32.0),
        idle_note(displayed),
    ))
    .alignment(HorizontalAlignment::Leading)
    .spacing(16.0)
}

/// Per-view layout cost ranked highest exclusive cost first for the displayed frame.
fn view_cost_section(displayed: &Computed<Option<FrameRow>>) -> impl View + use<> {
    let ranked = displayed
        .clone()
        .map(|row| {
            row.as_ref()
                .map_or_default(|row| Model::ranked_view_costs(row.sample()))
        })
        .computed();
    let has_costs = ranked.map(|rows| !rows.is_empty()).computed();

    vstack((
        parts::section_header(
            "Layout cost by view",
            "Ranked by exclusive measure + layout time for the selected frame.",
        ),
        when(has_costs, move || {
            List::for_each(SignalCollection::new(ranked.clone()), |row| {
                view_cost_row(&row)
            })
            .height(200.0)
        })
        .otherwise(|| {
            parts::empty_state("No per-view layout attribution recorded for this frame.")
        }),
    ))
    .alignment(HorizontalAlignment::Leading)
    .spacing(8.0)
}

fn view_cost_row(row: &ViewCostRow) -> impl View + use<> {
    let view_name = row.view().clone();
    let self_time = parts::format_us(u64::from(row.self_us()));
    let share = Str::from(format!("{:.0}%", row.share_pct()));
    let total_time = parts::format_us(u64::from(row.total_us()));
    let calls = Str::from(format!(
        "{}m / {}l",
        row.measure_calls(),
        row.layout_calls()
    ));

    hstack((
        text(view_name).body().bold(true),
        spacer(),
        text(self_time).body(),
        text(share).caption().foreground(MutedForeground),
        text(Str::from(format!("total {total_time}")))
            .caption()
            .foreground(MutedForeground),
        text(calls).caption().foreground(MutedForeground),
    ))
    .spacing(12.0)
    .padding_with(EdgeInsets::symmetric(4.0, 8.0))
}

/// Recent frames list allowing selection of any frame in the history window.
fn recent_frames_section(
    frames: Binding<Vec<FrameRow>>,
    selected_frame: &Binding<Option<u64>>,
) -> impl View + use<> {
    vstack((
        parts::section_header(
            "Recent frames",
            "Newest first. Click a frame to inspect its layout breakdown.",
        ),
        List::for_each(SignalCollection::new(frames), |row| recent_frame_row(&row))
            .selection(selected_frame)
            .height(160.0),
    ))
    .alignment(HorizontalAlignment::Leading)
    .spacing(8.0)
}

fn recent_frame_row(row: &FrameRow) -> impl View + use<> {
    let sample = row.sample();
    let title = Str::from(format!("#{}", row.id()));
    let kind = Str::from(sample.kind.name());
    let total = parts::format_us(u64::from(sample.total_us));
    let layout = parts::format_us(u64::from(sample.layout_us));
    let views = Str::from(format!("{} views", sample.view_costs.len()));

    hstack((
        text(title).body().bold(true),
        text(kind).caption().foreground(MutedForeground),
        spacer(),
        text(Str::from(format!("layout {layout}")))
            .caption()
            .foreground(MutedForeground),
        text(views).caption().foreground(MutedForeground),
        text(total).body(),
    ))
    .spacing(12.0)
    .padding_with(EdgeInsets::symmetric(4.0, 8.0))
}

/// Explains an idle frame rather than leaving a row of zeroes unexplained.
fn idle_note(displayed: &Computed<Option<FrameRow>>) -> impl View + use<> {
    let idle = displayed
        .clone()
        .map(|row| row.is_some_and(|frame| frame.sample().kind == FrameKind::Idle))
        .computed();

    when(idle, || {
        text("This frame did no work — the window had nothing new to show.")
            .caption()
            .foreground(MutedForeground)
    })
    .otherwise(|| ())
}

/// Projects one field of the displayed frame into displayable text.
fn field(
    displayed: &Computed<Option<FrameRow>>,
    project: impl Fn(&FrameSample) -> Str + Clone + 'static,
) -> Computed<Str> {
    displayed
        .clone()
        .map(move |row| {
            row.as_ref()
                .map_or_else(|| Str::from("—"), |frame| project(frame.sample()))
        })
        .computed()
}
