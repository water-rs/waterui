//! Reactive state the Inspector renders.
//!
//! Every field is a signal or a reactive collection, so an incoming event
//! updates exactly the views that depend on it. Nothing here is rebuilt
//! wholesale: a log line arriving does not disturb the frame chart, and a frame
//! arriving does not disturb the tree.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use waterui::Identifiable;
use waterui::prelude::*;
use waterui_chart::DataPoint;
use waterui_inspector_protocol::{
    Channel, ChannelSet, FrameSample, LogLevel, LogRecord, NodeId, SignalEvent, SignalId,
    StallSample, TargetInfo, TaskWindow, TreeNode, TreeUpdate,
};

use crate::audit::{AuditFinding, audit_tree};

/// How many frames the timeline keeps.
///
/// At 120 Hz this is about two and a half seconds — long enough to see a hitch
/// in context, short enough that the chart stays readable.
const FRAME_HISTORY: usize = 300;

/// How many log lines and signal events are retained.
const EVENT_HISTORY: usize = 500;

/// Where the inspector is in its connection lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Connection {
    /// Trying to reach the target.
    Connecting,
    /// Attached and streaming.
    Live,
    /// Detached; the reason is worth showing rather than hiding.
    Failed(Str),
}

/// A section of the inspector, and the sidebar selection type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Section {
    /// Connection and target summary.
    Overview,
    /// Frame timeline.
    Frames,
    /// Accessibility tree.
    Tree,
    /// Accessibility audit findings derived from the tree.
    Audit,
    /// Main-thread task occupancy.
    Tasks,
    /// Application logs.
    Logs,
    /// Reactive-graph activity.
    Signals,
}

impl Section {
    /// Every section, in sidebar order.
    pub const ALL: [Self; 7] = [
        Self::Overview,
        Self::Frames,
        Self::Tree,
        Self::Audit,
        Self::Tasks,
        Self::Logs,
        Self::Signals,
    ];

    /// Sidebar title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Frames => "Frames",
            Self::Tree => "View tree",
            Self::Audit => "Audit",
            Self::Tasks => "Tasks",
            Self::Logs => "Logs",
            Self::Signals => "Signals",
        }
    }

    /// The channel this section needs, if it needs one.
    #[must_use]
    pub const fn channel(self) -> Option<Channel> {
        match self {
            Self::Overview => None,
            Self::Frames => Some(Channel::Frames),
            Self::Tree | Self::Audit => Some(Channel::Tree),
            Self::Tasks => Some(Channel::Tasks),
            Self::Logs => Some(Channel::Logs),
            Self::Signals => Some(Channel::Signals),
        }
    }
}

impl Identifiable for Section {
    type Id = Self;

    fn id(&self) -> Self {
        *self
    }
}

/// One row of the flattened accessibility tree.
#[derive(Debug, Clone, PartialEq, Eq, Identifiable)]
#[non_exhaustive]
pub struct TreeRow {
    /// Node identity, which is also the reconciliation key.
    #[id]
    id: u64,
    /// Nesting depth, used for indentation.
    depth: usize,
    /// Node role.
    role: Str,
    /// Accessibility label, when the node has one.
    label: Option<Str>,
    /// Node value, when the node has one.
    value: Option<Str>,
    /// Formatted bounds, when the node is laid out.
    bounds: Option<Str>,
    /// Whether the node is hidden from assistive technology.
    hidden: bool,
    /// Whether the node accepts interaction.
    enabled: bool,
}

impl TreeRow {
    /// Node identity, which is also the reconciliation key.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Nesting depth, used for indentation.
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.depth
    }

    /// Node role.
    #[must_use]
    pub const fn role(&self) -> &Str {
        &self.role
    }

    /// Accessibility label, when the node has one.
    #[must_use]
    pub const fn label(&self) -> Option<&Str> {
        self.label.as_ref()
    }

    /// Node value, when the node has one.
    #[must_use]
    pub const fn value(&self) -> Option<&Str> {
        self.value.as_ref()
    }

    /// Formatted bounds, when the node is laid out.
    #[must_use]
    pub const fn bounds(&self) -> Option<&Str> {
        self.bounds.as_ref()
    }

    /// Whether the node is hidden from assistive technology.
    #[must_use]
    pub const fn hidden(&self) -> bool {
        self.hidden
    }

    /// Whether the node accepts interaction.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    #[expect(
        clippy::type_complexity,
        reason = "the tuple is the value's complete field list"
    )]
    pub fn into_parts(
        self,
    ) -> (
        u64,
        usize,
        Str,
        Option<Str>,
        Option<Str>,
        Option<Str>,
        bool,
        bool,
    ) {
        (
            self.id,
            self.depth,
            self.role,
            self.label,
            self.value,
            self.bounds,
            self.hidden,
            self.enabled,
        )
    }
}

/// One row of the recent-frames list.
#[derive(Debug, Clone, PartialEq, Identifiable)]
#[non_exhaustive]
pub struct FrameRow {
    /// Monotonic frame sequence number, which is also its identity.
    #[id]
    id: u64,
    /// Sample recorded for this frame.
    sample: FrameSample,
}

impl FrameRow {
    /// Monotonic frame sequence number (1-based).
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Sample recorded for this frame.
    #[must_use]
    pub const fn sample(&self) -> &FrameSample {
        &self.sample
    }
}

/// One row of the per-view layout cost table for a selected frame.
#[derive(Debug, Clone, PartialEq, Identifiable)]
#[non_exhaustive]
pub struct ViewCostRow {
    /// Human-readable view label, which is also its row identity.
    #[id]
    view: Str,
    /// Measure calls executed for this view during the frame.
    measure_calls: u32,
    /// Layout passes executed for this view during the frame.
    layout_calls: u32,
    /// Exclusive measure + layout time for this view, in microseconds.
    self_us: u32,
    /// Inclusive measure + layout time for this view subtree, in microseconds.
    total_us: u32,
    /// Share of the frame's layout cost (`0.0..=100.0`).
    share_pct: f32,
}

impl ViewCostRow {
    /// Human-readable view label.
    #[must_use]
    pub const fn view(&self) -> &Str {
        &self.view
    }

    /// Measure calls executed for this view during the frame.
    #[must_use]
    pub const fn measure_calls(&self) -> u32 {
        self.measure_calls
    }

    /// Layout passes executed for this view during the frame.
    #[must_use]
    pub const fn layout_calls(&self) -> u32 {
        self.layout_calls
    }

    /// Exclusive measure + layout time for this view, in microseconds.
    #[must_use]
    pub const fn self_us(&self) -> u32 {
        self.self_us
    }

    /// Inclusive measure + layout time for this view subtree, in microseconds.
    #[must_use]
    pub const fn total_us(&self) -> u32 {
        self.total_us
    }

    /// Percentage share of the frame's layout time.
    #[must_use]
    pub const fn share_pct(&self) -> f32 {
        self.share_pct
    }
}

/// One row of the task table.
#[derive(Debug, Clone, PartialEq, Eq, Identifiable)]
#[non_exhaustive]
pub struct TaskRow {
    /// Task type name, which is also its identity.
    #[id]
    id: Str,
    /// Polls in the last window.
    polls: u32,
    /// Mean wall time per poll.
    mean_us: u64,
    /// Longest single poll.
    max_us: u32,
    /// Polls that exceeded the frame budget.
    over_budget: u32,
}

impl TaskRow {
    /// Task type name, which is also its identity.
    #[must_use]
    pub const fn id(&self) -> &Str {
        &self.id
    }

    /// Polls in the last window.
    #[must_use]
    pub const fn polls(&self) -> u32 {
        self.polls
    }

    /// Mean wall time per poll.
    #[must_use]
    pub const fn mean_us(&self) -> u64 {
        self.mean_us
    }

    /// Longest single poll.
    #[must_use]
    pub const fn max_us(&self) -> u32 {
        self.max_us
    }

    /// Polls that exceeded the frame budget.
    #[must_use]
    pub const fn over_budget(&self) -> u32 {
        self.over_budget
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (Str, u32, u64, u32, u32) {
        (
            self.id,
            self.polls,
            self.mean_us,
            self.max_us,
            self.over_budget,
        )
    }
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq, Identifiable)]
#[non_exhaustive]
pub struct LogRow {
    /// Monotonic identity; log records have no natural key.
    #[id]
    id: u64,
    /// Severity.
    level: LogLevel,
    /// Emitting target.
    target: Str,
    /// Rendered message.
    message: Str,
    /// Source location, when the record carried one.
    origin: Option<Str>,
    /// Structured fields carried by the record (including semantic ids such as
    /// `node`, `signal`, and `task`).
    fields: Vec<(Str, Str)>,
}

impl LogRow {
    /// Monotonic identity; log records have no natural key.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Severity.
    #[must_use]
    pub const fn level(&self) -> LogLevel {
        self.level
    }

    /// Emitting target.
    #[must_use]
    pub const fn target(&self) -> &Str {
        &self.target
    }

    /// Rendered message.
    #[must_use]
    pub const fn message(&self) -> &Str {
        &self.message
    }

    /// Source location, when the record carried one.
    #[must_use]
    pub const fn origin(&self) -> Option<&Str> {
        self.origin.as_ref()
    }

    /// Structured fields carried by the record.
    #[must_use]
    pub const fn fields(&self) -> &[(Str, Str)] {
        self.fields.as_slice()
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (u64, LogLevel, Str, Str, Option<Str>) {
        (self.id, self.level, self.target, self.message, self.origin)
    }
}

/// One reactive-graph node, as the inspector understands it.
#[derive(Debug, Clone, PartialEq, Eq, Identifiable)]
#[non_exhaustive]
pub struct SignalRow {
    /// Node identity.
    #[id]
    id: u64,
    /// Type of the value it holds.
    type_name: Str,
    /// Where in the application it was created.
    origin: Str,
    /// Live watchers.
    subscribers: u32,
    /// Notifications observed since it appeared.
    notifications: u64,
    /// Whether the node has since been dropped.
    dropped: bool,
}

impl SignalRow {
    /// Node identity.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Type of the value it holds.
    #[must_use]
    pub const fn type_name(&self) -> &Str {
        &self.type_name
    }

    /// Where in the application it was created.
    #[must_use]
    pub const fn origin(&self) -> &Str {
        &self.origin
    }

    /// Live watchers.
    #[must_use]
    pub const fn subscribers(&self) -> u32 {
        self.subscribers
    }

    /// Notifications observed since it appeared.
    #[must_use]
    pub const fn notifications(&self) -> u64 {
        self.notifications
    }

    /// Whether the node has since been dropped.
    #[must_use]
    pub const fn dropped(&self) -> bool {
        self.dropped
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (u64, Str, Str, u32, u64, bool) {
        (
            self.id,
            self.type_name,
            self.origin,
            self.subscribers,
            self.notifications,
            self.dropped,
        )
    }
}

/// One stall, with whatever stack was affordable to capture.
#[derive(Debug, Clone, PartialEq, Identifiable)]
#[non_exhaustive]
pub struct StallRow {
    /// Monotonic identity; stalls have no natural key.
    #[id]
    id: u64,
    /// Task that overran.
    task_type: Str,
    /// Percentage of the frame budget consumed.
    usage_pct: f32,
    /// Wall time spent in the poll.
    wall_us: u64,
    /// Captured stack, empty when capture was rate-limited.
    backtrace: Vec<Str>,
}

impl StallRow {
    /// Monotonic identity; stalls have no natural key.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Task that overran.
    #[must_use]
    pub const fn task_type(&self) -> &Str {
        &self.task_type
    }

    /// Percentage of the frame budget consumed.
    #[must_use]
    pub const fn usage_pct(&self) -> f32 {
        self.usage_pct
    }

    /// Wall time spent in the poll.
    #[must_use]
    pub const fn wall_us(&self) -> u64 {
        self.wall_us
    }

    /// Captured stack, empty when capture was rate-limited.
    #[must_use]
    pub const fn backtrace(&self) -> &[Str] {
        self.backtrace.as_slice()
    }
}

/// Everything the Inspector displays.
#[derive(Clone)]
#[expect(
    missing_debug_implementations,
    reason = "a reactive model's fields are signals; their debug output is the type name, not the state"
)]
pub struct Model {
    /// Which pane is shown; also driven by the target asking to reveal a node.
    pub section: Binding<Option<Section>>,
    /// The node the target last asked to show, highlighted in the tree.
    pub revealed: Binding<Option<u64>>,
    /// The node the inspector is currently highlighting inside the running app.
    pub highlighted: Binding<Option<u64>>,
    /// Connection lifecycle.
    pub connection: Binding<Connection>,
    /// Endpoint being inspected.
    pub endpoint: Binding<Str>,
    /// What the target said it is.
    pub target: Binding<Option<TargetInfo>>,
    /// Channels the target can produce.
    pub available: Binding<ChannelSet>,
    /// Channels currently subscribed.
    pub subscribed: Binding<ChannelSet>,
    /// Events lost, per channel, since the session began.
    pub dropped: Binding<u64>,

    /// Most recent frame.
    pub last_frame: Binding<Option<FrameSample>>,
    /// Recent frames, newest first, bounded by `FRAME_HISTORY`.
    pub frames: Binding<Vec<FrameRow>>,
    /// Explicitly selected frame id in the frames pane, or `None` to follow the latest frame.
    pub selected_frame: Binding<Option<u64>>,
    /// Frame durations, oldest first, for the timeline.
    pub frame_series: Binding<Vec<DataPoint>>,
    /// Frame budget in microseconds, for the timeline's reference line.
    pub frame_budget_us: Binding<u32>,
    /// Frames observed.
    pub frames_seen: Binding<u64>,

    /// Flattened accessibility tree.
    pub tree: Binding<Vec<TreeRow>>,
    /// Accessibility audit findings derived from the live tree.
    pub audit: Binding<Vec<AuditFinding>>,
    /// Task occupancy for the last window.
    pub tasks: Binding<Vec<TaskRow>>,
    /// Recent log lines, newest last.
    pub logs: Binding<Vec<LogRow>>,
    /// Reactive-graph nodes, busiest first.
    pub signals: Binding<Vec<SignalRow>>,
    /// Recent stalls, newest first.
    pub stalls: Binding<Vec<StallRow>>,

    /// Bookkeeping that backs the reactive collections.
    tracking: Rc<RefCell<Tracking>>,
}

/// State that exists only to turn deltas into the collections above.
#[derive(Default)]
struct Tracking {
    tree_nodes: BTreeMap<NodeId, TreeNode>,
    tree_root: Option<NodeId>,
    signals: BTreeMap<SignalId, SignalRow>,
    next_row_id: u64,
}

impl Tracking {
    const fn next_id(&mut self) -> u64 {
        let id = self.next_row_id;
        self.next_row_id = self.next_row_id.wrapping_add(1);
        id
    }
}

impl Default for Model {
    fn default() -> Self {
        Self::new()
    }
}

impl Model {
    /// Creates an empty model, before anything has connected.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: Binding::container(Connection::Connecting),
            endpoint: Binding::container(Str::from("")),
            target: Binding::container(None),
            available: Binding::container(ChannelSet::empty()),
            subscribed: Binding::container(ChannelSet::default_subscription()),
            dropped: Binding::u64(0),
            last_frame: Binding::container(None),
            frames: Binding::container(Vec::new()),
            selected_frame: Binding::container(None),
            frame_series: Binding::container(Vec::new()),
            frame_budget_us: Binding::u32(0),
            frames_seen: Binding::u64(0),
            tree: Binding::container(Vec::new()),
            audit: Binding::container(Vec::new()),
            tasks: Binding::container(Vec::new()),
            logs: Binding::container(Vec::new()),
            signals: Binding::container(Vec::new()),
            stalls: Binding::container(Vec::new()),
            section: Binding::container(Some(Section::Overview)),
            revealed: Binding::container(None),
            highlighted: Binding::container(None),
            tracking: Rc::new(RefCell::new(Tracking::default())),
        }
    }

    /// Shows `node`, because someone asked to inspect it in the application.
    ///
    /// Opens the tree, subscribes to it if it was not already — a request to
    /// see a node is a request for the channel that carries it — and marks the
    /// node so the pane can reveal it.
    pub fn apply_select(&self, node: u64) {
        self.subscribed.with_mut(|set| *set |= ChannelSet::TREE);
        self.section.set(Some(Section::Tree));
        self.revealed.set(Some(node));
    }

    /// Records a frame and advances the timeline.
    pub fn apply_frame(&self, sample: FrameSample) {
        let mut frame_number = 0;
        self.frames_seen.with_mut(|seen| {
            *seen += 1;
            frame_number = *seen;
        });
        self.frame_budget_us.set(sample.budget_us);

        self.frame_series.with_mut(|series| {
            if series.len() >= FRAME_HISTORY {
                series.remove(0);
            }
            // Re-index so the x axis is always "frames ago", independent of how many
            // frames the session has seen in total.
            #[expect(
            clippy::cast_precision_loss,
            reason = "a frame duration in microseconds is far inside f32's exact-integer range"
        )]
            series.push(DataPoint::new(0.0, sample.total_us as f32 / 1000.0));
            for (index, point) in series.iter_mut().enumerate() {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "the series is bounded by FRAME_HISTORY, far inside f32's exact-integer range"
                )]
                {
                    point.x = index as f32;
                }
            }
        });
        let row = FrameRow {
            id: frame_number,
            sample: sample.clone(),
        };
        self.frames.with_mut(|frames| {
            frames.insert(0, row);
            if frames.len() > FRAME_HISTORY {
                frames.truncate(FRAME_HISTORY);
            }
        });
        self.last_frame.set(Some(sample));
    }

    /// Resolves which frame row the frames pane should display: the explicitly
    /// selected frame when still in the history window, otherwise the newest
    /// frame.
    #[must_use]
    pub fn resolve_selected_frame(frames: &[FrameRow], selected: Option<u64>) -> Option<FrameRow> {
        selected
            .and_then(|id| frames.iter().find(|row| row.id == id).cloned())
            .or_else(|| frames.first().cloned())
    }

    /// Ranks the per-view layout costs of `sample` by exclusive layout cost
    /// descending, breaking ties by inclusive cost, total call count, and view
    /// name.
    #[must_use]
    pub fn ranked_view_costs(sample: &FrameSample) -> Vec<ViewCostRow> {
        let self_sum: u64 = sample
            .view_costs
            .iter()
            .map(|entry| u64::from(entry.self_us))
            .sum();
        let denominator = if sample.layout_us > 0 {
            u64::from(sample.layout_us).max(self_sum)
        } else {
            self_sum
        };

        let mut rows: Vec<ViewCostRow> = sample
            .view_costs
            .iter()
            .map(|entry| {
                #[expect(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    reason = "percentages in 0..=100 from microsecond totals fit f32"
                )]
                let share_pct = if denominator == 0 {
                    0.0
                } else {
                    (f64::from(entry.self_us) / denominator as f64 * 100.0) as f32
                };
                ViewCostRow {
                    view: Str::from(entry.view.clone()),
                    measure_calls: entry.measure_calls,
                    layout_calls: entry.layout_calls,
                    self_us: entry.self_us,
                    total_us: entry.total_us,
                    share_pct,
                }
            })
            .collect();

        rows.sort_by(|left, right| {
            right
                .self_us
                .cmp(&left.self_us)
                .then_with(|| right.total_us.cmp(&left.total_us))
                .then_with(|| {
                    right
                        .measure_calls
                        .saturating_add(right.layout_calls)
                        .cmp(&left.measure_calls.saturating_add(left.layout_calls))
                })
                .then_with(|| left.view.as_str().cmp(right.view.as_str()))
        });
        rows
    }

    /// Applies a tree update and re-flattens the display rows.
    pub fn apply_tree(&self, update: TreeUpdate) {
        {
            let mut tracking = self.tracking.borrow_mut();
            if update.full {
                tracking.tree_nodes.clear();
            }
            tracking.tree_root = Some(update.root);
            for node in update.changed {
                tracking.tree_nodes.insert(node.id, node);
            }
            for id in update.removed {
                tracking.tree_nodes.remove(&id);
            }
        }
        // `replace` notifies once; the collection then diffs by id, so an
        // unchanged row keeps its view rather than being rebuilt.
        self.tree.set(self.flatten_tree());
        let target = self.target.snapshot();
        let tracking = self.tracking.borrow();
        self.audit.set(audit_tree(
            &tracking.tree_nodes,
            tracking.tree_root,
            target.as_ref(),
        ));
    }

    /// Walks the tree depth-first into indented display rows.
    fn flatten_tree(&self) -> Vec<TreeRow> {
        let tracking = self.tracking.borrow();
        let Some(root) = tracking.tree_root else {
            return Vec::new();
        };

        let mut rows = Vec::with_capacity(tracking.tree_nodes.len());
        let mut stack = vec![(root, 0_usize)];
        // A malformed tree must not hang the inspector, so a node is emitted at
        // most once however the backend wired its children.
        let mut visited = std::collections::BTreeSet::new();

        while let Some((id, depth)) = stack.pop() {
            let Some(node) = tracking.tree_nodes.get(&id) else {
                continue;
            };
            if !visited.insert(id) {
                continue;
            }
            rows.push(TreeRow {
                id: id.0,
                depth,
                role: Str::from(node.role.clone()),
                label: node.label.clone().map(Str::from),
                value: node.value.clone().map(Str::from),
                bounds: node.bounds.map(|bounds| {
                    Str::from(format!(
                        "{:.0}, {:.0}  {:.0}×{:.0}",
                        bounds.x, bounds.y, bounds.width, bounds.height
                    ))
                }),
                hidden: node.state.hidden,
                enabled: node.state.enabled,
            });
            for child in node.children.iter().rev() {
                stack.push((*child, depth + 1));
            }
        }
        rows
    }

    /// Replaces the task table with the newest window.
    pub fn apply_tasks(&self, window: TaskWindow) {
        let rows = window
            .tasks
            .into_iter()
            .map(|task| TaskRow {
                mean_us: task
                    .wall_us_total
                    .checked_div(u64::from(task.polls))
                    .unwrap_or(0),
                id: Str::from(short_type_name(&task.task_type)),
                polls: task.polls,
                max_us: task.wall_us_max,
                over_budget: task.over_budget,
            })
            .collect();
        self.tasks.set(rows);
    }

    /// Records a stall, newest first.
    pub fn apply_stall(&self, stall: StallSample) {
        let id = self.tracking.borrow_mut().next_id();
        self.stalls.with_mut(|rows| {
            rows.insert(
                0,
                StallRow {
                    id,
                    task_type: Str::from(short_type_name(&stall.task_type)),
                    usage_pct: stall.usage_pct,
                    wall_us: stall.wall_us,
                    backtrace: stall.backtrace.into_iter().map(Str::from).collect(),
                },
            );
            rows.truncate(EVENT_HISTORY);
        });
    }

    /// Appends a log line, dropping the oldest once the buffer is full.
    pub fn apply_log(&self, record: LogRecord) {
        let id = self.tracking.borrow_mut().next_id();
        self.logs.with_mut(|rows| {
            if rows.len() >= EVENT_HISTORY {
                rows.remove(0);
            }
            rows.push(LogRow {
                id,
                level: record.level,
                target: Str::from(record.target),
                message: Str::from(record.message),
                origin: record
                    .file
                    .map(|file| Str::from(format!("{file}:{}", record.line.unwrap_or(0)))),
                fields: record
                    .fields
                    .into_iter()
                    .map(|(key, value)| (Str::from(key), Str::from(value)))
                    .collect(),
            });
        });
    }

    /// Folds a reactive-graph event into the node table.
    pub fn apply_signal(&self, event: SignalEvent) {
        {
            let mut tracking = self.tracking.borrow_mut();
            match event {
                SignalEvent::Created(info) => {
                    tracking.signals.insert(
                        info.node,
                        SignalRow {
                            id: info.node.0,
                            type_name: Str::from(short_type_name(&info.type_name)),
                            origin: Str::from(format!(
                                "{}:{}:{}",
                                info.file, info.line, info.column
                            )),
                            subscribers: 0,
                            notifications: 0,
                            dropped: false,
                        },
                    );
                }
                SignalEvent::Subscribed { node, subscribers }
                | SignalEvent::Unsubscribed { node, subscribers } => {
                    if let Some(row) = tracking.signals.get_mut(&node) {
                        row.subscribers = subscribers;
                    }
                }
                SignalEvent::Notified { node, subscribers } => {
                    if let Some(row) = tracking.signals.get_mut(&node) {
                        row.subscribers = subscribers;
                        row.notifications = row.notifications.saturating_add(1);
                    }
                }
                SignalEvent::Dropped { node } => {
                    if let Some(row) = tracking.signals.get_mut(&node) {
                        row.dropped = true;
                    }
                }
            }
        }

        let mut rows: Vec<SignalRow> = self.tracking.borrow().signals.values().cloned().collect();
        // Busiest first: the reason to open this channel is to find what is
        // firing more than it should.
        rows.sort_by_key(|row| core::cmp::Reverse(row.notifications));
        rows.truncate(EVENT_HISTORY);
        self.signals.set(rows);
    }

    /// Records events the target could not deliver.
    pub fn apply_drop(&self, events: u64) {
        self.dropped
            .with_mut(|dropped| *dropped = dropped.saturating_add(events));
    }

    /// Clears everything that belongs to a connection, keeping UI preferences.
    pub fn reset_stream(&self) {
        *self.tracking.borrow_mut() = Tracking::default();
        self.tree.set(Vec::new());
        self.audit.set(Vec::new());
        self.tasks.set(Vec::new());
        self.signals.set(Vec::new());
        self.stalls.set(Vec::new());
        self.last_frame.set(None);
        self.frames.set(Vec::new());
        self.selected_frame.set(None);
        self.frame_series.set(Vec::new());
        self.highlighted.set(None);
    }
}

/// Trims a Rust type name down to something a table can show.
///
/// Fully-qualified generic future types run to hundreds of characters; the tail
/// is the part that identifies them.
fn short_type_name(name: &str) -> String {
    let trimmed = name.rsplit("::").next().unwrap_or(name);
    if trimmed.len() > 48 {
        format!("{}…", &trimmed[..47])
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{Model, short_type_name};
    use waterui::Signal;
    use waterui_inspector_protocol::{Bounds, NodeId, NodeState, TreeNode, TreeUpdate};

    fn node(id: u64, children: &[u64]) -> TreeNode {
        TreeNode {
            id: NodeId(id),
            role: String::from("group"),
            label: None,
            value: None,
            bounds: Some(Bounds {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }),
            state: NodeState::default(),
            children: children.iter().copied().map(NodeId).collect(),
        }
    }

    #[test]
    fn a_tree_flattens_depth_first_with_depth() {
        let model = Model::new();
        model.apply_tree(TreeUpdate {
            revision: 0,
            root: NodeId(1),
            focus: None,
            full: true,
            changed: vec![node(1, &[2, 3]), node(2, &[4]), node(3, &[]), node(4, &[])],
            removed: Vec::new(),
        });

        let rows = model.tree.snapshot();
        assert_eq!(
            rows.iter()
                .map(|row| (row.id, row.depth))
                .collect::<Vec<_>>(),
            vec![(1, 0), (2, 1), (4, 2), (3, 1)]
        );
    }

    /// A backend that reports a cycle must not hang the inspector.
    #[test]
    fn a_cyclic_tree_terminates() {
        let model = Model::new();
        model.apply_tree(TreeUpdate {
            revision: 0,
            root: NodeId(1),
            focus: None,
            full: true,
            changed: vec![node(1, &[2]), node(2, &[1])],
            removed: Vec::new(),
        });

        assert_eq!(model.tree.snapshot().len(), 2);
    }

    #[test]
    fn a_delta_updates_only_what_it_names() {
        let model = Model::new();
        model.apply_tree(TreeUpdate {
            revision: 0,
            root: NodeId(1),
            focus: None,
            full: true,
            changed: vec![node(1, &[2, 3]), node(2, &[]), node(3, &[])],
            removed: Vec::new(),
        });

        model.apply_tree(TreeUpdate {
            revision: 1,
            root: NodeId(1),
            focus: None,
            full: false,
            changed: vec![node(1, &[2])],
            removed: vec![NodeId(3)],
        });

        assert_eq!(
            model
                .tree
                .snapshot()
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn long_type_names_are_trimmed_to_their_tail() {
        assert_eq!(short_type_name("core::future::Ready<i32>"), "Ready<i32>");
        assert_eq!(short_type_name("Short"), "Short");
        assert_eq!(short_type_name(&"x".repeat(100)).chars().count(), 48);
    }

    #[test]
    fn ranked_view_costs_orders_by_self_then_total_then_name() {
        use waterui_inspector_protocol::event::ViewLayoutCost;
        use waterui_inspector_protocol::{FrameKind, FrameSample};

        let sample = FrameSample {
            kind: FrameKind::Refresh,
            layout_us: 1000,
            encode_us: 200,
            present_us: 100,
            total_us: 1300,
            budget_us: 8333,
            refresh_hz: 120.0,
            layers: 4,
            clip_depth: 1,
            view_costs: vec![
                ViewLayoutCost {
                    view: String::from("PaddingLayout"),
                    measure_calls: 2,
                    layout_calls: 2,
                    self_us: 100,
                    total_us: 250,
                },
                ViewLayoutCost {
                    view: String::from("Text"),
                    measure_calls: 8,
                    layout_calls: 4,
                    self_us: 600,
                    total_us: 600,
                },
                ViewLayoutCost {
                    view: String::from("VStackLayout"),
                    measure_calls: 1,
                    layout_calls: 1,
                    self_us: 100,
                    total_us: 900,
                },
            ],
        };

        let ranked = Model::ranked_view_costs(&sample);
        let names: Vec<&str> = ranked.iter().map(|row| row.view().as_str()).collect();
        assert_eq!(names, vec!["Text", "VStackLayout", "PaddingLayout"]);
        assert!((ranked[0].share_pct() - 60.0).abs() < 0.01);
        assert!((ranked[1].share_pct() - 10.0).abs() < 0.01);
    }

    #[test]
    fn selecting_a_frame_pins_its_breakdown_and_reset_clears_selection() {
        use waterui_inspector_protocol::event::ViewLayoutCost;
        use waterui_inspector_protocol::{FrameKind, FrameSample};

        let model = Model::new();
        model.apply_frame(FrameSample {
            kind: FrameKind::Refresh,
            layout_us: 500,
            encode_us: 100,
            present_us: 50,
            total_us: 650,
            budget_us: 8333,
            refresh_hz: 120.0,
            layers: 2,
            clip_depth: 1,
            view_costs: vec![ViewLayoutCost {
                view: String::from("Text"),
                measure_calls: 3,
                layout_calls: 1,
                self_us: 400,
                total_us: 400,
            }],
        });
        model.apply_frame(FrameSample {
            kind: FrameKind::Idle,
            layout_us: 0,
            encode_us: 0,
            present_us: 0,
            total_us: 0,
            budget_us: 8333,
            refresh_hz: 120.0,
            layers: 2,
            clip_depth: 1,
            view_costs: Vec::new(),
        });

        let frames = model.frames.snapshot();
        assert_eq!(frames.len(), 2);
        // Without an explicit selection, the newest frame (#2) is displayed.
        assert_eq!(
            Model::resolve_selected_frame(&frames, None).map(|row| row.id()),
            Some(2)
        );
        // Selecting frame #1 pins its view cost breakdown even after #2 arrived.
        model.selected_frame.set(Some(1));
        let pinned = Model::resolve_selected_frame(&frames, model.selected_frame.snapshot())
            .expect("pinned frame");
        assert_eq!(pinned.id(), 1);
        assert_eq!(Model::ranked_view_costs(pinned.sample()).len(), 1);

        model.reset_stream();
        assert_eq!(model.frames.snapshot().len(), 0);
        assert_eq!(model.selected_frame.snapshot(), None);
    }
}
