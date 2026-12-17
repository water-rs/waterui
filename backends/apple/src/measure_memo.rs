//! Persistent measure memoization at the leaf boundary.
//!
//! Core's `with_memoized_children` dedups child measures inside a single
//! layout call, but nothing dedups across calls: a nested stack negotiates
//! each leaf at a handful of distinct proposals per level, and an unmemoized
//! leaf re-runs its whole compute — probing every child — on every consult.
//! Call counts then multiply by the probe fan-out at each level, which is
//! exponential over nested containers (a depth-8 eager stack drives hundreds
//! of millions of leaf measures and never reaches first paint).
//!
//! Every `NativeLeaf` wraps its `SubView` in a [`MemoizingSubView`], so each
//! consult at a repeated proposal hits the leaf's cache instead of
//! re-descending its subtree — containers, delegates, metadata wrappers and
//! fallback leaves alike. Entries are keyed on the proposal's bits and stamped
//! with the global generation; any measure-relevant mutation anywhere calls
//! [`invalidate`], which bumps the generation and stales every cache at
//! once. The policy is deliberately conservative — a leaf that forgets to
//! invalidate is the failure mode, so every port calls `invalidate` from the
//! same places it would request a relayout, plus content mutations that
//! resize without one (text rebuilds, container resyncs, lazy viewport
//! measurements).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, StretchAxis, SubView, ViewDimensions,
};

/// Upper bound on distinct proposals tracked before first paint so a runaway
/// layout pass cannot exhaust process memory.
const MAX_TRACKED_PROPOSALS: usize = 65_536;

/// Layout counters captured across startup up to first paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LayoutStats {
    pub layout_sessions: u64,
    pub child_measures: u64,
    pub distinct_proposals: u64,
}

impl LayoutStats {
    /// Formats the counters in the log marker format parsed by CI shards.
    #[must_use]
    pub fn format_marker(self) -> String {
        format!(
            "waterui_layout_stats: layout_sessions={} child_measures={} distinct_proposals={}",
            self.layout_sessions, self.child_measures, self.distinct_proposals
        )
    }
}

/// Process-local layout measurement counter set sealed once first paint logs.
pub struct LayoutStatsTracker {
    sealed: AtomicBool,
    layout_sessions: AtomicU64,
    child_measures: AtomicU64,
    distinct_proposals: Mutex<Option<HashSet<u64>>>,
}

impl LayoutStatsTracker {
    const fn new() -> Self {
        Self {
            sealed: AtomicBool::new(false),
            layout_sessions: AtomicU64::new(0),
            child_measures: AtomicU64::new(0),
            distinct_proposals: Mutex::new(None),
        }
    }

    pub fn record_session(&self) {
        if !self.sealed.load(Ordering::Relaxed) {
            self.layout_sessions.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_measure(&self, proposal_key: u64) {
        if self.sealed.load(Ordering::Relaxed) {
            return;
        }
        self.child_measures.fetch_add(1, Ordering::Relaxed);
        let mut guard = self
            .distinct_proposals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seen = guard.get_or_insert_with(HashSet::new);
        if seen.len() < MAX_TRACKED_PROPOSALS {
            seen.insert(proposal_key);
        }
        drop(guard);
    }

    pub fn finish_and_snapshot(&self) -> LayoutStats {
        self.sealed.store(true, Ordering::Relaxed);
        let distinct_proposals = self
            .distinct_proposals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map_or(0, |seen| seen.len() as u64);
        LayoutStats {
            layout_sessions: self.layout_sessions.load(Ordering::Relaxed),
            child_measures: self.child_measures.load(Ordering::Relaxed),
            distinct_proposals,
        }
    }
}

static STARTUP_LAYOUT_STATS: LayoutStatsTracker = LayoutStatsTracker::new();

/// Records one container layout session against the startup counter.
pub fn record_layout_session() {
    STARTUP_LAYOUT_STATS.record_session();
}

/// Seals startup layout tracking and returns the final counters for logging.
pub fn take_startup_layout_stats() -> LayoutStats {
    STARTUP_LAYOUT_STATS.finish_and_snapshot()
}

/// The negotiation epoch: bumped by every measure-affecting mutation.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Marks every memoized measure stale tree-wide. Call it wherever a leaf's
/// measure-relevant inputs change — content rebuilds, child resyncs, bound
/// value updates that resize.
pub fn invalidate() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// `ProposalSize` bits packed into a key — `None` is `0`, so `Some(-0.0)`
/// never aliases it and NaN proposals key consistently.
fn key(proposal: ProposalSize) -> u64 {
    let w = proposal.width.map_or(0_u64, |v| u64::from(v.to_bits()) + 1);
    let h = proposal
        .height
        .map_or(0_u64, |v| u64::from(v.to_bits()) + 1);
    (w << 32) | h
}

/// A leaf's `(proposal -> dimensions)` cache for the current epoch.
///
/// Entries outliving a bound flush lazily: at 128 entries the map clears,
/// which bounds memory and amortizes the re-miss into the next epoch.
#[derive(Default)]
struct MeasureMemo {
    inner: RefCell<HashMap<u64, (u64, ViewDimensions)>>,
}

impl MeasureMemo {
    /// Answers `compute()` cached on `proposal` for the current epoch.
    fn measure(
        &self,
        proposal: ProposalSize,
        compute: impl FnOnce() -> ViewDimensions,
    ) -> ViewDimensions {
        let generation = GENERATION.load(Ordering::Relaxed);
        let key = key(proposal);
        STARTUP_LAYOUT_STATS.record_measure(key);
        if let Some((stamped, dimensions)) = self.inner.borrow().get(&key)
            && *stamped == generation
        {
            return dimensions.clone();
        }
        let dimensions = compute();
        let mut map = self.inner.borrow_mut();
        if map.len() >= 128 {
            map.clear();
        }
        map.insert(key, (generation, dimensions.clone()));
        dimensions
    }
}

/// Wraps any leaf `SubView` in a [`MeasureMemo`]: repeated probes at the same
/// proposal hit the cache instead of re-running the leaf's compute. Wrapping
/// at the `NativeLeaf` boundary memoizes delegates (env/metadata wrappers,
/// `AnyView`, fallback leaves) that have no memo of their own.
pub struct MemoizingSubView {
    inner: Box<dyn SubView>,
    memo: MeasureMemo,
}

impl MemoizingSubView {
    pub fn new(inner: Box<dyn SubView>) -> Self {
        Self {
            inner,
            memo: MeasureMemo {
                inner: RefCell::new(HashMap::new()),
            },
        }
    }
}

impl fmt::Debug for MemoizingSubView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoizingSubView").finish_non_exhaustive()
    }
}

impl SubView for MemoizingSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        self.inner.resolve_extent(bounds, proposal)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.memo.measure(proposal, || self.inner.measure(proposal))
    }
    fn stretch_axis(&self) -> StretchAxis {
        self.inner.stretch_axis()
    }
    fn priority(&self) -> i32 {
        self.inner.priority()
    }
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use waterui_core::layout::{ProposalSize, Size, ViewDimensions};

    use super::{LayoutStats, LayoutStatsTracker, MeasureMemo, invalidate, key};

    fn dimensions(width: f32) -> ViewDimensions {
        ViewDimensions::new(Size::new(width, 0.0))
    }

    #[test]
    fn distinct_proposals_key_distinctly() {
        let free = ProposalSize::new(None, None);
        let zero = ProposalSize::new(Some(0.0), Some(0.0));
        let negative_zero = ProposalSize::new(Some(-0.0), Some(0.0));
        // `None` is `0`, so a real bound must never alias it — even the
        // all-zero-bit `Some(-0.0)`.
        assert_ne!(key(free), key(zero));
        assert_ne!(key(zero), key(negative_zero));
        assert_ne!(
            key(ProposalSize::new(Some(1.0), None)),
            key(ProposalSize::new(None, Some(1.0)))
        );
        // NaN proposals key consistently — same bits, same key.
        assert_eq!(
            key(ProposalSize::new(Some(f32::NAN), None)),
            key(ProposalSize::new(Some(f32::NAN), None))
        );
    }

    #[test]
    fn a_repeated_proposal_computes_once() {
        let memo = MeasureMemo::default();
        let calls = AtomicUsize::new(0);
        let compute = || {
            calls.fetch_add(1, AtomicOrdering::Relaxed);
            dimensions(7.0)
        };
        let proposal = ProposalSize::new(Some(100.0), None);
        memo.measure(proposal, compute);
        memo.measure(proposal, compute);
        memo.measure(ProposalSize::new(Some(50.0), None), compute);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }

    #[test]
    fn invalidation_recomputes_every_leaf() {
        let memo = MeasureMemo::default();
        let calls = AtomicUsize::new(0);
        let compute = || {
            calls.fetch_add(1, AtomicOrdering::Relaxed);
            dimensions(7.0)
        };
        let proposal = ProposalSize::new(Some(100.0), None);
        memo.measure(proposal, compute);
        invalidate();
        memo.measure(proposal, compute);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 2);
    }

    #[test]
    fn the_cache_stays_bounded() {
        let memo = MeasureMemo::default();
        let mut value = 0.0_f32;
        for _ in 0..300 {
            value += 1.0;
            memo.measure(ProposalSize::new(Some(value), Some(value)), || {
                dimensions(value)
            });
        }
        // The 128-entry bound cleared the map at least once rather than
        // growing without limit.
        assert!(memo.inner.borrow().len() <= 128);
    }

    #[test]
    fn layout_stats_tracker_counts_sessions_measures_distinct_proposals_and_seals() {
        let tracker = LayoutStatsTracker::new();
        tracker.record_session();
        tracker.record_session();

        let p1 = key(ProposalSize::new(Some(100.0), None));
        let p2 = key(ProposalSize::new(Some(200.0), Some(300.0)));
        tracker.record_measure(p1);
        tracker.record_measure(p1);
        tracker.record_measure(p2);

        let stats = tracker.finish_and_snapshot();
        assert_eq!(
            stats,
            LayoutStats {
                layout_sessions: 2,
                child_measures: 3,
                distinct_proposals: 2,
            }
        );
        assert_eq!(
            stats.format_marker(),
            "waterui_layout_stats: layout_sessions=2 child_measures=3 distinct_proposals=2"
        );

        // Once sealed at first paint, subsequent activity does not mutate counts.
        tracker.record_session();
        tracker.record_measure(key(ProposalSize::new(None, None)));
        let sealed = tracker.finish_and_snapshot();
        assert_eq!(sealed.layout_sessions, 2);
        assert_eq!(sealed.child_measures, 3);
        assert_eq!(sealed.distinct_proposals, 0);
    }
}
