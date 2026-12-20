// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use std::sync::Arc;

/// Shared mutable state carried by the hydrolysis dispatcher.
pub struct HydroState<E: crate::text::TextEngine> {
    /// Thread-safe text service built on the session's text engine, shared
    /// with worker-thread layout measurement via `Arc`. See [`TextService`].
    pub(crate) text: Arc<TextService<E>>,
    pub(crate) text_scenes: crate::text::TextScenes,
    pub(crate) measurement: MeasurementCaches,
    /// Per-frame work counters for the fine-grained frame model; see
    /// [`crate::renderer::FrameWorkCounters`].
    pub(crate) counters: FrameWorkCounters,
    /// The layout-signal dependency set being collected by the one
    /// `BuiltSubview` layout pass in flight — `Some` only for the duration of
    /// that pass, installed by `layout_if_needed` and taken back before it
    /// returns. `watch_signal` and `measure_signal` record every signal the
    /// pass reads into it; outside a pass it stays `None` (a pass never
    /// nests: `RenderNode::layout` does not lay out a retained sub-view).
    pub(in crate::renderer) layout_dependencies: Option<LayoutDependencies<E>>,
    /// Nesting depth of active [`RenderNode::layout_in`] calls; size reports
    /// queued during layout flush once the outermost pass completes so watchers
    /// never re-enter an in-flight layout or borrow active tree `RefCell`s.
    pub(in crate::renderer) layout_depth: usize,
    /// Committed placed sizes recorded by `WrapperEffect::ReportSize` during
    /// the current layout pass, drained when `layout_depth` returns to zero.
    pub(in crate::renderer) pending_size_reports:
        Vec<(waterui_layout::ReportSize, waterui_core::layout::Size)>,
    /// Advances whenever the session's fonts gain faces after text was
    /// shaped — a web page's faces arriving after its first frame. Every text
    /// measurement reads it through [`Self::measuring_text`], so a cached
    /// layout that measured text is laid out again when a face arrives.
    pub(crate) font_revision: nami::Binding<u64>,
    #[cfg(all(target_vendor = "apple", hydrolysis_cherenkov))]
    pub(crate) sf_symbols: crate::widgets::visual::sf_symbol::SfSymbolCache,
    /// Per-view measure and layout timing collector active during a frame when
    /// an inspector is subscribed to `Channel::Frames`.
    #[cfg(hydrolysis_inspector)]
    pub(crate) layout_costs: Option<LayoutCostCollector>,
}

/// Active per-view measure and layout cost accumulator for one frame.
#[cfg(hydrolysis_inspector)]
#[derive(Debug, Default)]
pub struct LayoutCostCollector {
    stack: Vec<ActiveCostFrame>,
    entries: std::collections::HashMap<String, AccumulatedViewCost>,
}

#[cfg(hydrolysis_inspector)]
#[derive(Debug)]
struct ActiveCostFrame {
    label: String,
    kind: CostPassKind,
    started_at: Instant,
    child_ns: u128,
}

#[cfg(hydrolysis_inspector)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostPassKind {
    Measure,
    Layout,
}

#[cfg(hydrolysis_inspector)]
#[derive(Debug, Default)]
struct AccumulatedViewCost {
    measure_calls: u32,
    layout_calls: u32,
    self_ns: u128,
    total_ns: u128,
}

#[cfg(hydrolysis_inspector)]
impl LayoutCostCollector {
    const MAX_REPORTED_VIEWS: usize = 64;

    pub(crate) fn push(&mut self, label: String, kind: CostPassKind) {
        self.stack.push(ActiveCostFrame {
            label,
            kind,
            started_at: Instant::now(),
            child_ns: 0,
        });
    }

    pub(crate) fn pop(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        let elapsed_ns = frame.started_at.elapsed().as_nanos();
        self.record_popped(frame.label, frame.kind, elapsed_ns, frame.child_ns);
    }

    fn record_popped(
        &mut self,
        label: String,
        kind: CostPassKind,
        elapsed_ns: u128,
        child_ns: u128,
    ) {
        let self_ns = elapsed_ns.saturating_sub(child_ns);
        let already_on_stack = self.stack.iter().any(|ancestor| ancestor.label == label);
        if let Some(parent) = self.stack.last_mut() {
            parent.child_ns = parent.child_ns.saturating_add(elapsed_ns);
        }
        let entry = self.entries.entry(label).or_default();
        match kind {
            CostPassKind::Measure => {
                entry.measure_calls = entry.measure_calls.saturating_add(1);
            }
            CostPassKind::Layout => {
                entry.layout_calls = entry.layout_calls.saturating_add(1);
            }
        }
        entry.self_ns = entry.self_ns.saturating_add(self_ns);
        if !already_on_stack {
            entry.total_ns = entry.total_ns.saturating_add(elapsed_ns);
        }
    }

    pub(crate) fn finish(self) -> Vec<waterui_inspector_protocol::event::ViewLayoutCost> {
        let mut costs: Vec<waterui_inspector_protocol::event::ViewLayoutCost> = self
            .entries
            .into_iter()
            .map(
                |(view, acc)| waterui_inspector_protocol::event::ViewLayoutCost {
                    view,
                    measure_calls: acc.measure_calls,
                    layout_calls: acc.layout_calls,
                    self_us: u32::try_from(acc.self_ns / 1_000).unwrap_or(u32::MAX),
                    total_us: u32::try_from(acc.total_ns / 1_000).unwrap_or(u32::MAX),
                },
            )
            .collect();
        costs.sort_by(|left, right| {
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
                .then_with(|| left.view.cmp(&right.view))
        });
        costs.truncate(Self::MAX_REPORTED_VIEWS);
        costs
    }
}

impl<E: crate::text::TextEngine> HydroState<E> {
    pub(crate) fn new(text: E) -> Self {
        Self {
            text: Arc::new(TextService::new(text)),
            text_scenes: crate::text::TextScenes::default(),
            measurement: MeasurementCaches::default(),
            counters: FrameWorkCounters::default(),
            layout_dependencies: None,
            layout_depth: 0,
            pending_size_reports: Vec::new(),
            font_revision: nami::Binding::container(0),
            #[cfg(all(target_vendor = "apple", hydrolysis_cherenkov))]
            sf_symbols: crate::widgets::visual::sf_symbol::SfSymbolCache::new(),
            #[cfg(hydrolysis_inspector)]
            layout_costs: None,
        }
    }

    /// The text service, for a measurement: the read records the session's
    /// font revision as a dependency of the layout pass in flight.
    pub(crate) fn measuring_text(&mut self) -> &Arc<TextService<E>> {
        let font_revision = self.font_revision.clone();
        let _ = self.measure_signal(&font_revision);
        &self.text
    }
}

impl<E: crate::text::TextEngine> core::fmt::Debug for HydroState<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HydroState").finish_non_exhaustive()
    }
}

#[cfg(all(test, hydrolysis_inspector))]
mod layout_cost_tests {
    use super::{ActiveCostFrame, CostPassKind, Instant, LayoutCostCollector};

    #[test]
    fn attributes_exclusive_and_inclusive_costs_without_double_counting_nested_same_label() {
        let mut collector = LayoutCostCollector::default();
        let now = Instant::now();

        // Outer VStack -> Inner VStack -> Text
        collector.stack.push(ActiveCostFrame {
            label: String::from("VStackLayout"),
            kind: CostPassKind::Layout,
            started_at: now,
            child_ns: 0,
        });
        collector.stack.push(ActiveCostFrame {
            label: String::from("VStackLayout"),
            kind: CostPassKind::Layout,
            started_at: now,
            child_ns: 0,
        });
        collector.stack.push(ActiveCostFrame {
            label: String::from("Text"),
            kind: CostPassKind::Measure,
            started_at: now,
            child_ns: 0,
        });

        // Text took 400us
        let text = collector.stack.pop().unwrap();
        collector.record_popped(text.label, text.kind, 400_000, text.child_ns);

        // Inner VStack took 500us total (100us self + 400us Text)
        let inner = collector.stack.pop().unwrap();
        collector.record_popped(inner.label, inner.kind, 500_000, inner.child_ns);

        // Outer VStack took 700us total (200us self + 500us Inner VStack)
        let outer = collector.stack.pop().unwrap();
        collector.record_popped(outer.label, outer.kind, 700_000, outer.child_ns);

        let costs = collector.finish();
        assert_eq!(costs.len(), 2);
        assert_eq!(costs[0].view, "Text");
        assert_eq!(costs[0].measure_calls, 1);
        assert_eq!(costs[0].layout_calls, 0);
        assert_eq!(costs[0].self_us, 400);
        assert_eq!(costs[0].total_us, 400);

        assert_eq!(costs[1].view, "VStackLayout");
        assert_eq!(costs[1].measure_calls, 0);
        assert_eq!(costs[1].layout_calls, 2);
        // 200us (outer) + 100us (inner) = 300us self; 700us inclusive (not 700 + 500 = 1200).
        assert_eq!(costs[1].self_us, 300);
        assert_eq!(costs[1].total_us, 700);
    }
}
