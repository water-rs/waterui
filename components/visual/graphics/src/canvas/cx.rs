//! The drawing context a canvas's closure records into, and the retained
//! recording it produces.

use alloc::boxed::Box;
use alloc::rc::{Rc, Weak};
use alloc::sync::Arc;
use alloc::vec::Vec;
use arc_swap::ArcSwapOption;
use core::any::Any;
use core::cell::{Cell, RefCell};
use core::fmt;
use core::hash::Hash;
use core::time::Duration;
use std::collections::{HashMap, HashSet};

use nami::watcher::{BoxWatcherGuard, Context};
use nami::{Computed, Signal, SignalExt as _};
use waterui_core::layout::{Rect, Size};
use waterui_core::{Environment, contract_violation};
use waterui_layout::Affine2;
#[cfg(feature = "text")]
use waterui_text::styled::StyledStr;

use crate::canvas::accessibility::{
    AccessibilityElement, CanvasAccessibilityElement, ResolvedAccessibilityElement,
};
use crate::canvas::cell::SignalCell;
use crate::canvas::drawing::Drawing;
use crate::canvas::geometry::Shape;
use crate::canvas::operand::Operand;
use crate::canvas::paint::{IntoPaint, Layer, Paint, Sampling, Shadow, StrokeStyle, affine};
use crate::canvas::resource::{GlyphRun, ImageSource};
#[cfg(feature = "text")]
use crate::canvas::text::TextPlacement;
use crate::color::{Color, WorkingColor};
use crate::draw::{Instant, Recorder, Region, ShapeData, kurbo};
use crate::host::{NextFrame, RedrawHandle};

/// A discrete periodic clock created by [`Cx::every`].
struct PeriodicClock {
    interval: Duration,
    /// First frame instant presented after the clock was created.
    anchor: Option<Instant>,
    cell: SignalCell<Duration>,
}

/// A one-shot delay clock created by [`Cx::after`].
struct OneshotClock {
    delay: Duration,
    /// First frame instant presented after the clock was created.
    anchor: Option<Instant>,
    cell: SignalCell<bool>,
}

fn duration_from_nanos_u128(nanos: u128) -> Duration {
    const NANOS_PER_SEC: u128 = 1_000_000_000;
    let secs = u64::try_from(nanos / NANOS_PER_SEC).unwrap_or(u64::MAX);
    let subsec_nanos =
        u32::try_from(nanos % NANOS_PER_SEC).expect("subsecond nanoseconds fit in u32");
    Duration::new(secs, subsec_nanos)
}

/// The stepped elapsed value (`steps * interval`) of a periodic clock at `now`.
fn periodic_step(anchor: Instant, now: Instant, interval: Duration) -> Duration {
    let interval_nanos = interval.as_nanos();
    let elapsed_nanos = now.saturating_duration_since(anchor).as_nanos();
    let steps = elapsed_nanos / interval_nanos;
    duration_from_nanos_u128(steps.saturating_mul(interval_nanos))
}

/// The next instant after `now` at which a periodic clock advances.
fn next_periodic_due(anchor: Instant, now: Instant, interval: Duration) -> Option<Instant> {
    let interval_nanos = interval.as_nanos();
    let elapsed_nanos = now.saturating_duration_since(anchor).as_nanos();
    let next_steps = (elapsed_nanos / interval_nanos).saturating_add(1);
    let next_offset = duration_from_nanos_u128(next_steps.saturating_mul(interval_nanos));
    anchor.checked_add(next_offset)
}

/// What every context of one mounted canvas shares.
pub struct Shared {
    pub(crate) env: Environment,
    invalidator: Arc<ArcSwapOption<RedrawHandle>>,
    pub(crate) size: SignalCell<Size>,
    pub(crate) scale_factor: SignalCell<f32>,
    pub(crate) clock: SignalCell<Duration>,
    /// The clocks [`Cx::time_until`] handed out, each with the time it holds
    /// at.
    bounded_clocks: RefCell<Vec<(Duration, SignalCell<Duration>)>>,
    /// The discrete-cadence clocks [`Cx::every`] handed out.
    periodic_clocks: RefCell<Vec<PeriodicClock>>,
    /// The pending one-shot timers [`Cx::after`] handed out.
    oneshot_clocks: RefCell<Vec<OneshotClock>>,
    /// Regions whose retained structure (`Cx::scope` / `Cx::each`) changed and
    /// needs refreshing before the next recording or accessibility read.
    pending: RefCell<Vec<Stale>>,
    /// The installed regions whose recording needs updating in place at the
    /// host's next prepare pass, in the order they changed.
    stale: RefCell<Vec<Stale>>,
    /// Number of mounted child accessibility elements in this canvas.
    accessibility_count: Cell<usize>,
    /// Monotonic revision bumped whenever child accessibility elements or
    /// their bound signals change.
    pub(crate) accessibility_revision: SignalCell<u64>,
}

/// An installed region whose structure or resource binding changed.
pub enum Stale {
    /// A part to refresh or record again.
    Part(Weak<Part>),
    /// A collection whose items changed.
    Each(Weak<dyn Collection>),
}

impl Stale {
    fn clear_queued(&self) {
        match self {
            Self::Part(part) => {
                if let Some(part) = part.upgrade() {
                    part.clear_stale_queued();
                }
            }
            Self::Each(list) => {
                if let Some(list) = list.upgrade() {
                    list.clear_stale_queued();
                }
            }
        }
    }
}

impl Shared {
    /// The shared state of a canvas mounted in `env`, reading its box from
    /// `size`: the cell the [`Canvas`](crate::canvas::Canvas) created.
    pub(crate) fn new(env: Environment, size: SignalCell<Size>) -> Rc<Self> {
        Rc::new(Self {
            env,
            invalidator: Arc::new(ArcSwapOption::empty()),
            size,
            scale_factor: SignalCell::new(1.0),
            clock: SignalCell::new(Duration::ZERO),
            bounded_clocks: RefCell::new(Vec::new()),
            periodic_clocks: RefCell::new(Vec::new()),
            oneshot_clocks: RefCell::new(Vec::new()),
            pending: RefCell::new(Vec::new()),
            stale: RefCell::new(Vec::new()),
            accessibility_count: Cell::new(0),
            accessibility_revision: SignalCell::new(0),
        })
    }

    pub(crate) fn register_accessibility(&self) {
        self.accessibility_count
            .set(self.accessibility_count.get() + 1);
    }

    pub(crate) fn unregister_accessibility(&self) {
        self.accessibility_count
            .set(self.accessibility_count.get().saturating_sub(1));
    }

    pub(crate) const fn has_accessibility(&self) -> bool {
        self.accessibility_count.get() > 0
    }

    pub(crate) fn mark_accessibility_dirty(&self) {
        let next = self.accessibility_revision.snapshot().wrapping_add(1);
        self.accessibility_revision.set(&Context::from(next));
    }

    pub(crate) fn set_invalidator(&self, invalidator: Option<RedrawHandle>) {
        self.invalidator.store(invalidator.map(Arc::new));
    }

    pub(crate) fn redraw_handle(&self) -> RedrawHandle {
        let slot = Arc::clone(&self.invalidator);
        RedrawHandle::new(move || {
            if let Some(invalidator) = slot.load_full() {
                invalidator.request_redraw();
            }
        })
    }

    /// Asks the host for a pass: an attribute or the structure changed.
    pub(crate) fn invalidate(&self) {
        if let Some(invalidator) = self.invalidator.load_full() {
            invalidator.request_redraw();
        }
    }

    /// A new clock that holds at `end`.
    fn bounded_clock(&self, end: Duration) -> SignalCell<Duration> {
        let clock = SignalCell::new(Duration::ZERO);
        self.bounded_clocks.borrow_mut().push((end, clock.clone()));
        clock
    }

    /// A new discrete periodic clock stepping by `interval`.
    fn periodic_clock(&self, interval: Duration) -> SignalCell<Duration> {
        let cell = SignalCell::new(Duration::ZERO);
        self.periodic_clocks.borrow_mut().push(PeriodicClock {
            interval,
            anchor: None,
            cell: cell.clone(),
        });
        cell
    }

    /// A new one-shot clock flipping to `true` after `delay`.
    fn oneshot_clock(&self, delay: Duration) -> SignalCell<bool> {
        let cell = SignalCell::new(false);
        self.oneshot_clocks.borrow_mut().push(OneshotClock {
            delay,
            anchor: None,
            cell: cell.clone(),
        });
        cell
    }

    /// Advances every observed clock to `now` (with `mounted` as the canvas's
    /// mount instant): the unbounded clock and bounded clocks to `now - mounted`,
    /// periodic clocks to the latest completed step since their anchor, and
    /// one-shot clocks whose delay has elapsed to `true`. Clocks no recording
    /// holds any more (and fired one-shots) are forgotten.
    pub(crate) fn advance_clocks(&self, now: Instant, mounted: Instant) {
        let elapsed = now.saturating_duration_since(mounted);
        if self.clock.observed() && self.clock.snapshot() != elapsed {
            self.clock.set(&Context::from(elapsed));
        }

        // Collect updates before releasing each borrow so watchers that
        // re-record a scope and register new clocks never trip a `RefCell`
        // borrow conflict.
        let bounded_updates: Vec<(SignalCell<Duration>, Duration)> = {
            let mut bounded = self.bounded_clocks.borrow_mut();
            bounded.retain(|(_, clock)| clock.is_alive());
            bounded
                .iter()
                .filter_map(|(end, clock)| {
                    let clamped = elapsed.min(*end);
                    (clock.observed() && clock.snapshot() != clamped)
                        .then(|| (clock.clone(), clamped))
                })
                .collect()
        };
        for (clock, value) in bounded_updates {
            clock.set(&Context::from(value));
        }

        let periodic_updates: Vec<(SignalCell<Duration>, Duration)> = {
            let mut periodic = self.periodic_clocks.borrow_mut();
            periodic.retain(|clock| clock.cell.is_alive());
            periodic
                .iter_mut()
                .filter_map(|clock| {
                    let anchor = *clock.anchor.get_or_insert(now);
                    let stepped = periodic_step(anchor, now, clock.interval);
                    (clock.cell.observed() && clock.cell.snapshot() != stepped)
                        .then(|| (clock.cell.clone(), stepped))
                })
                .collect()
        };
        for (clock, value) in periodic_updates {
            clock.set(&Context::from(value));
        }

        let oneshot_updates: Vec<SignalCell<bool>> = {
            let mut oneshot = self.oneshot_clocks.borrow_mut();
            let mut fired = Vec::new();
            oneshot.retain_mut(|clock| {
                if !clock.cell.is_alive() {
                    return false;
                }
                let anchor = *clock.anchor.get_or_insert(now);
                if now.saturating_duration_since(anchor) >= clock.delay {
                    fired.push(clock.cell.clone());
                    false
                } else {
                    true
                }
            });
            fired
        };
        for clock in oneshot_updates {
            if !clock.snapshot() {
                clock.set(&Context::from(true));
            }
        }
    }

    /// The frames the observed clocks still advance on, merged across
    /// unbounded, bounded, periodic, and one-shot clocks.
    pub(crate) fn frame_request(&self, now: Instant) -> NextFrame {
        let mut next = if self.clock.observed() {
            NextFrame::Perpetual
        } else if self
            .bounded_clocks
            .borrow()
            .iter()
            .any(|(end, clock)| clock.observed() && clock.snapshot() < *end)
        {
            NextFrame::Finite
        } else {
            NextFrame::Idle
        };

        {
            let mut periodic = self.periodic_clocks.borrow_mut();
            periodic.retain(|clock| clock.cell.is_alive());
            for clock in periodic.iter_mut() {
                if clock.cell.observed() {
                    let anchor = *clock.anchor.get_or_insert(now);
                    if let Some(due) = next_periodic_due(anchor, now, clock.interval) {
                        next = next.merge(NextFrame::At(due));
                    }
                }
            }
        }

        {
            let mut oneshot = self.oneshot_clocks.borrow_mut();
            oneshot.retain(|clock| clock.cell.is_alive());
            for clock in oneshot.iter_mut() {
                if clock.cell.observed() && !clock.cell.snapshot() {
                    let anchor = *clock.anchor.get_or_insert(now);
                    if let Some(due) = anchor.checked_add(clock.delay) {
                        next = next.merge(NextFrame::At(due));
                    }
                }
            }
        }

        next
    }

    /// Queues a structural refresh (`Cx::scope` / `Cx::each`) for the next
    /// frame and asks the host for a pass.
    pub(crate) fn queue_pending(&self, stale: Stale) {
        self.pending.borrow_mut().push(stale);
        self.invalidate();
    }

    /// Queues `stale` to record again in place without requesting an extra
    /// invalidation (used when a pending structural refresh already requested
    /// the frame).
    fn queue_stale(&self, stale: Stale) {
        self.stale.borrow_mut().push(stale);
    }

    /// Queues `stale` to record again in place at the host's next update and
    /// asks the host for a pass.
    pub(crate) fn mark_stale(&self, stale: Stale) {
        self.stale.borrow_mut().push(stale);
        self.invalidate();
    }

    /// Runs all pending `Cx::scope` refreshes and `Cx::each` reconciliations,
    /// queueing every region whose recording changed into `stale`.
    pub(crate) fn flush_structure(self: &Rc<Self>) {
        let mut a11y_dirty = false;
        loop {
            let pending = core::mem::take(&mut *self.pending.borrow_mut());
            if pending.is_empty() {
                break;
            }
            for item in pending {
                match item {
                    Stale::Part(part) => {
                        if let Some(part) = part.upgrade() {
                            a11y_dirty |= part.refresh(self);
                        }
                    }
                    Stale::Each(list) => {
                        if let Some(list) = list.upgrade() {
                            let (structural, changed_a11y) = list.reconcile(self);
                            a11y_dirty |= changed_a11y;
                            if structural && list.mark_stale_queued() {
                                self.queue_stale(Stale::Each(Rc::downgrade(&list)));
                            }
                        }
                    }
                }
            }
        }
        if a11y_dirty {
            self.mark_accessibility_dirty();
        }
    }

    /// The regions queued since the last call.
    pub(crate) fn take_stale(&self) -> Vec<Stale> {
        core::mem::take(&mut *self.stale.borrow_mut())
    }

    /// Discards queued stale regions and resets their deduplication flags
    /// before a fresh full-canvas recording installs every part anew.
    pub(crate) fn clear_stale(&self) {
        for stale in self.take_stale() {
            stale.clear_queued();
        }
    }
}

/// Re-records a [`Cx::scope`] part against its signal's current value.
type ScopeRefresh = dyn Fn(&Rc<Shared>) -> Recording;

/// A part of the canvas recorded as a region of its own: a
/// [`Cx::scope`] region, an item of a [`Cx::each`], or a single command
/// whose resource can change. It records again in place, without the rest
/// of the canvas.
pub struct Part {
    pub(crate) recording: RefCell<Recording>,
    /// Its region in the installed recording, once installed.
    pub(crate) handle: RefCell<Option<Region>>,
    /// Re-records this part's [`Cx::scope`] body when `refresh_pending` is set.
    refresh: Option<Box<ScopeRefresh>>,
    /// Whether this scope's signal changed since its last refresh.
    refresh_pending: Cell<bool>,
    /// Whether this part is currently queued in `Shared::stale`.
    stale_queued: Cell<bool>,
}

impl Part {
    pub(crate) fn new(recording: Recording) -> Rc<Self> {
        Rc::new(Self {
            recording: RefCell::new(recording),
            handle: RefCell::new(None),
            refresh: None,
            refresh_pending: Cell::new(false),
            stale_queued: Cell::new(false),
        })
    }

    fn with_refresh(
        recording: Recording,
        refresh: impl Fn(&Rc<Shared>) -> Recording + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            recording: RefCell::new(recording),
            handle: RefCell::new(None),
            refresh: Some(Box::new(refresh)),
            refresh_pending: Cell::new(false),
            stale_queued: Cell::new(false),
        })
    }

    /// Marks this [`Cx::scope`] part as needing a deferred refresh on the next
    /// frame, deduplicating multiple writes before `prepare`.
    fn mark_refresh(self: &Rc<Self>, shared: &Shared) {
        if !self.refresh_pending.replace(true) {
            shared.queue_pending(Stale::Part(Rc::downgrade(self)));
        }
    }

    /// Marks this part's installed region as stale (for resource changes such
    /// as image/font/text updates) and asks the host for a pass, deduplicating
    /// repeated marks before `prepare`.
    pub(crate) fn mark_stale(self: &Rc<Self>, shared: &Shared) {
        if !self.stale_queued.replace(true) {
            shared.mark_stale(Stale::Part(Rc::downgrade(self)));
        }
    }

    /// Queues this part's installed region as stale without requesting another
    /// invalidation.
    fn enqueue_stale(self: &Rc<Self>, shared: &Shared) {
        if !self.stale_queued.replace(true) {
            shared.queue_stale(Stale::Part(Rc::downgrade(self)));
        }
    }

    fn clear_stale_queued(&self) {
        self.stale_queued.set(false);
    }

    /// Re-runs this [`Cx::scope`] body if dirty, swapping the retained
    /// recording and queueing the region for re-recording. Returns whether
    /// accessibility children may have changed.
    fn refresh(self: &Rc<Self>, shared: &Rc<Shared>) -> bool {
        if !self.refresh_pending.replace(false) {
            return false;
        }
        let Some(refresh) = &self.refresh else {
            return false;
        };
        let had_accessibility = shared.has_accessibility();
        let next = refresh(shared);
        // The replaced recording drops after the borrow ends: what it kept
        // may observe the canvas.
        let replaced = core::mem::replace(&mut *self.recording.borrow_mut(), next);
        drop(replaced);
        self.enqueue_stale(shared);
        had_accessibility || shared.has_accessibility()
    }

    /// Records the part as a region of `recorder`, through `record`.
    pub(crate) fn install(self: &Rc<Self>, recorder: &mut Recorder, record: &mut RecordPart<'_>) {
        self.stale_queued.set(false);
        let handle = recorder.region(|recorder| record(self, recorder));
        *self.handle.borrow_mut() = Some(handle);
    }

    /// Records the installed part again in place, through `record`.
    pub(crate) fn rerecord(self: &Rc<Self>, record: &mut RecordPart<'_>) {
        self.stale_queued.set(false);
        let handle = self.handle.borrow_mut().take();
        if let Some(handle) = handle {
            handle.record(|recorder| record(self, recorder));
            *self.handle.borrow_mut() = Some(handle);
        }
    }
}

/// Records a part's commands into the recorder of its region.
pub type RecordPart<'a> = dyn FnMut(&Rc<Part>, &mut Recorder) + 'a;

/// A [`Cx::each`] as the scene installs it.
pub trait Collection {
    /// Records the items, each a region of its own, inside one region.
    fn install(&self, recorder: &mut Recorder, record: &mut RecordPart<'_>);
    /// Reconciles any pending collection change into entries and item signals.
    /// Returns `(structural, accessibility_changed)`.
    fn reconcile(&self, shared: &Rc<Shared>) -> (bool, bool);
    /// Brings the installed regions in line with the items: removed items
    /// leave, new ones record, moved ones move — and nothing else records.
    fn apply(&self, record: &mut RecordPart<'_>);
    /// Visits every active item's part in collection order.
    fn visit_parts(&self, visit: &mut dyn FnMut(&Rc<Part>));
    /// Marks this collection as queued in `Shared::stale`; returns `true` when
    /// it was not already queued.
    fn mark_stale_queued(&self) -> bool;
    /// Resets the `Shared::stale` queued flag.
    fn clear_stale_queued(&self);
}

/// One retained command, holding its operands as signals.
pub enum Node {
    Fill {
        shape: Computed<ShapeData>,
        paint: Computed<Paint>,
    },
    Stroke {
        shape: Computed<ShapeData>,
        style: Computed<StrokeStyle>,
        paint: Computed<Paint>,
    },
    Shadow {
        shape: Computed<ShapeData>,
        shadow: Computed<Shadow>,
    },
    Image {
        image: Computed<ImageSource>,
        dst: Computed<Rect>,
        sampling: Sampling,
    },
    Glyphs {
        run: Computed<GlyphRun>,
        paint: Computed<Paint>,
    },
    #[cfg(feature = "text")]
    Text {
        text: Computed<StyledStr>,
        placement: Computed<TextPlacement>,
    },
    Draw {
        drawing: Drawing,
        transform: Computed<Affine2>,
    },
    Clip {
        shape: Computed<ShapeData>,
        body: Recording,
    },
    Transform {
        transform: Computed<Affine2>,
        body: Recording,
    },
    Layer {
        layer: Computed<Layer>,
        body: Recording,
    },
    /// A part recorded as a region of its own.
    Part(Rc<Part>),
    /// A keyed collection of regions ([`Cx::each`]).
    Each(Rc<dyn Collection>),
    /// A child accessibility element ([`Cx::accessibility`]).
    Accessibility(ResolvedAccessibilityElement),
}

/// What one closure scope recorded: its commands, and the values it keeps
/// alive for as long as it is part of the canvas.
#[derive(Default)]
pub struct Recording {
    pub(crate) nodes: Vec<Node>,
    kept: Vec<Box<dyn Any>>,
}

impl Recording {
    /// Whether this recording or any dynamic scope inside it may publish child
    /// accessibility elements.
    pub(crate) fn may_contain_accessibility(&self) -> bool {
        self.nodes.iter().any(|node| match node {
            Node::Accessibility(_) | Node::Part(_) | Node::Each(_) => true,
            Node::Clip { body, .. } | Node::Transform { body, .. } | Node::Layer { body, .. } => {
                body.may_contain_accessibility()
            }
            _ => false,
        })
    }

    /// Collects all active child accessibility elements in recording order,
    /// applying enclosing transforms to their logical bounds.
    pub(crate) fn collect_accessibility(
        &self,
        transform: kurbo::Affine,
        seen: &mut HashSet<u64>,
        out: &mut Vec<CanvasAccessibilityElement>,
    ) {
        for node in &self.nodes {
            match node {
                Node::Accessibility(element) => {
                    let snapshot = element.snapshot(transform);
                    if !seen.insert(snapshot.id()) {
                        contract_violation!(
                            "Cx::accessibility: two child accessibility elements share id {}; the later element is skipped",
                            snapshot.id()
                        );
                        continue;
                    }
                    out.push(snapshot);
                }
                Node::Clip { body, .. } | Node::Layer { body, .. } => {
                    body.collect_accessibility(transform, seen, out);
                }
                Node::Transform {
                    transform: local,
                    body,
                } => {
                    let combined = transform * affine(local.snapshot());
                    body.collect_accessibility(combined, seen, out);
                }
                Node::Part(part) => {
                    part.recording
                        .borrow()
                        .collect_accessibility(transform, seen, out);
                }
                Node::Each(list) => {
                    list.visit_parts(&mut |part| {
                        part.recording
                            .borrow()
                            .collect_accessibility(transform, seen, out);
                    });
                }
                _ => {}
            }
        }
    }
}

impl fmt::Debug for Recording {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recording")
            .field("commands", &self.nodes.len())
            .field("kept", &self.kept.len())
            .finish()
    }
}

/// The drawing context a [`Canvas`](crate::canvas::Canvas) closure records
/// into.
///
/// Every operand takes a value or a signal; a signal stays bound, and its
/// change updates that operand of the recording in place. State is scoped by
/// closures — [`clip`](Self::clip), [`transform`](Self::transform),
/// [`layer`](Self::layer) — so there is nothing to save or restore.
///
/// The closure runs once. Structure that depends on a value re-records
/// locally: [`each`](Self::each) keeps one sub-recording per item key, and
/// [`scope`](Self::scope) re-records one region when its signal changes.
pub struct Cx {
    shared: Rc<Shared>,
    recording: Recording,
}

impl fmt::Debug for Cx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cx")
            .field("recording", &self.recording)
            .finish_non_exhaustive()
    }
}

/// Lowers a shape operand to the recorded shape data it draws.
fn shape_signal<S: Shape>(shape: impl Into<Operand<S>>) -> Computed<ShapeData> {
    shape
        .into()
        .into_computed()
        .map(|shape: S| shape.lower())
        .computed()
}

impl Cx {
    pub(crate) const fn new(shared: Rc<Shared>) -> Self {
        Self {
            shared,
            recording: Recording {
                nodes: Vec::new(),
                kept: Vec::new(),
            },
        }
    }

    pub(crate) fn finish(self) -> Recording {
        self.recording
    }

    /// Records `body` into a recording of its own.
    fn sub(&self, body: impl FnOnce(&mut Self)) -> Recording {
        let mut cx = Self::new(Rc::clone(&self.shared));
        body(&mut cx);
        cx.recording
    }

    fn paint<P: IntoPaint>(&self, paint: impl Into<Operand<P>>) -> Computed<Paint> {
        P::resolve(paint.into().into_computed(), &self.shared.env)
    }

    /// The canvas's box, in points: a signal that follows layout.
    #[must_use]
    pub fn size(&self) -> Computed<Size> {
        Computed::new(self.shared.size.clone())
    }

    /// The target surface's physical pixel scale factor.
    #[must_use]
    pub fn scale_factor(&self) -> Computed<f32> {
        Computed::new(self.shared.scale_factor.clone())
    }

    /// The time since the canvas was mounted.
    ///
    /// It advances once per presented frame while something observes it — a
    /// live operand derived from it, or a [`scope`](Self::scope) over it —
    /// and stops when nothing does, so a canvas that does not animate
    /// presents no frames.
    #[must_use]
    pub fn time(&self) -> Computed<Duration> {
        Computed::new(self.shared.clock.clone())
    }

    /// Whether the environment requests reduced motion, as a reactive signal.
    ///
    /// Defaults to `false` when the host has not installed
    /// [`ReduceMotion`](waterui_structural_transition::ReduceMotion).
    #[must_use]
    pub fn reduce_motion(&self) -> Computed<bool> {
        crate::host::reduce_motion(&self.shared.env)
    }

    /// The time since the canvas was mounted, held at `end` once it gets
    /// there.
    ///
    /// It is a clock like [`time`](Self::time), advancing once per presented
    /// frame while something observes it. Once it reaches `end` it no longer
    /// counts as observing the clock, so a canvas whose only clock readers
    /// have all reached their end presents no more frames.
    #[must_use]
    pub fn time_until(&self, end: Duration) -> Computed<Duration> {
        Computed::new(self.shared.bounded_clock(end))
    }

    /// A discrete clock that steps on multiples of `interval` (`0`, `interval`,
    /// `2 * interval`, …), anchored to the first frame presented after this
    /// clock is created.
    ///
    /// Between steps the canvas asks the host for a single wake at the next
    /// step instant ([`NextFrame::At`]) rather than presenting continuous
    /// display-link frames. Creating one inside a [`scope`](Self::scope) starts
    /// cleanly at `0` whenever that scope re-records, and dropping it when the
    /// scope leaves stops all wakes.
    ///
    /// A zero `interval` is a contract violation; in release builds it falls
    /// back to [`Self::time`].
    #[must_use]
    pub fn every(&self, interval: Duration) -> Computed<Duration> {
        if interval.is_zero() {
            contract_violation!(
                "Cx::every: interval must be non-zero; falling back to the per-frame clock"
            );
            return self.time();
        }
        Computed::new(self.shared.periodic_clock(interval))
    }

    /// A one-shot signal that starts `false` and flips permanently to `true`
    /// once `delay` has elapsed from the first frame presented after this
    /// signal is created.
    ///
    /// While observed and still `false`, the canvas asks the host for a single
    /// wake at the due instant ([`NextFrame::At`]); once `true` or unobserved,
    /// it asks for no frames.
    #[must_use]
    pub fn after(&self, delay: Duration) -> Computed<bool> {
        Computed::new(self.shared.oneshot_clock(delay))
    }

    /// A thread-safe handle that asks the host for another frame from any thread.
    #[must_use]
    pub fn redraw_handle(&self) -> RedrawHandle {
        self.shared.redraw_handle()
    }

    /// `color` resolved in the canvas's environment: a theme colour as a
    /// signal of working-space colours, for building gradients and other
    /// paints from theme colours.
    #[must_use]
    pub fn resolve(&self, color: impl Into<Color>) -> Computed<WorkingColor> {
        color.into().resolve(&self.shared.env)
    }

    /// Ties `value` to this recording's lifetime: it is dropped when the
    /// recording is — when the canvas unmounts, or when the enclosing
    /// [`scope`](Self::scope) re-records or [`each`](Self::each) item is
    /// removed. A hardware source opened for the drawing closes then.
    pub fn keep(&mut self, value: impl Any) {
        self.recording.kept.push(Box::new(value));
    }

    /// Fills `shape` with `paint`.
    pub fn fill<S: Shape, P: IntoPaint>(
        &mut self,
        shape: impl Into<Operand<S>>,
        paint: impl Into<Operand<P>>,
    ) {
        let node = Node::Fill {
            shape: shape_signal(shape),
            paint: self.paint(paint),
        };
        self.recording.nodes.push(node);
    }

    /// Strokes `shape`'s outline in `style` with `paint`.
    pub fn stroke<S: Shape, P: IntoPaint>(
        &mut self,
        shape: impl Into<Operand<S>>,
        style: impl Into<Operand<StrokeStyle>>,
        paint: impl Into<Operand<P>>,
    ) {
        let node = Node::Stroke {
            shape: shape_signal(shape),
            style: style.into().into_computed(),
            paint: self.paint(paint),
        };
        self.recording.nodes.push(node);
    }

    /// Casts `shadow` from `shape`.
    pub fn shadow<S: Shape>(
        &mut self,
        shape: impl Into<Operand<S>>,
        shadow: impl Into<Operand<Shadow>>,
    ) {
        self.recording.nodes.push(Node::Shadow {
            shape: shape_signal(shape),
            shadow: shadow.into().into_computed(),
        });
    }

    /// Draws `image` scaled into `rect` with `sampling`.
    ///
    /// A signal of images swaps the picture; what the target made of each
    /// image is its [`status`](ImageSource::status).
    pub fn image_sampled(
        &mut self,
        image: impl Into<Operand<ImageSource>>,
        rect: impl Into<Operand<Rect>>,
        sampling: Sampling,
    ) {
        // Its own part: a new image is a new registration, which records
        // this one command again.
        self.isolate(Node::Image {
            image: image.into().into_computed(),
            dst: rect.into().into_computed(),
            sampling,
        });
    }

    /// Draws `image` scaled into `rect` with linear filtering.
    ///
    /// A signal of images swaps the picture; what the target made of each
    /// image is its [`status`](ImageSource::status).
    pub fn image(
        &mut self,
        image: impl Into<Operand<ImageSource>>,
        rect: impl Into<Operand<Rect>>,
    ) {
        self.image_sampled(image, rect, Sampling::Linear);
    }

    /// Records `node` as a part of its own, so a change of the resource it
    /// draws records only it again.
    fn isolate(&mut self, node: Node) {
        let part = Part::new(Recording {
            nodes: alloc::vec![node],
            kept: Vec::new(),
        });
        self.recording.nodes.push(Node::Part(part));
    }

    /// Draws `run`'s glyphs, exactly as positioned, with `paint`.
    pub fn glyphs<P: IntoPaint>(
        &mut self,
        run: impl Into<Operand<GlyphRun>>,
        paint: impl Into<Operand<P>>,
    ) {
        // Its own part: a run in a font not yet registered records this
        // one command again.
        let node = Node::Glyphs {
            run: run.into().into_computed(),
            paint: self.paint(paint),
        };
        self.isolate(node);
    }

    /// Draws styled `text` anchored by `placement`.
    ///
    /// The target lays the text out with its own text stack, so it matches
    /// every other `Text` on the screen, and resolves its colours, locale
    /// and fonts in the canvas's environment. The canvas never measures: the
    /// [`placement`](TextPlacement) names the anchor, the alignment of the
    /// lines and the edge of the box the anchor sits at, and the width
    /// lines break at. Text whose box layout must know stays a `Text` view
    /// over the canvas.
    ///
    /// A signal of text lays it out again and swaps the layout, and so does
    /// a signal of placements whose alignment or width changed; one whose
    /// origin alone changed moves the laid-out text, animated when the
    /// change carries an animation.
    #[cfg(feature = "text")]
    pub fn text(
        &mut self,
        text: impl Into<Operand<StyledStr>>,
        placement: impl Into<Operand<TextPlacement>>,
    ) {
        // Its own part: a new text is a new layout, which records this one
        // command again.
        self.isolate(Node::Text {
            text: text.into().into_computed(),
            placement: placement.into().into_computed(),
        });
    }

    /// Draws `drawing` under `transform`.
    pub fn draw(&mut self, drawing: &Drawing, transform: impl Into<Operand<Affine2>>) {
        self.recording.nodes.push(Node::Draw {
            drawing: drawing.clone(),
            transform: transform.into().into_computed(),
        });
    }

    /// Publishes a child accessibility element in the current drawing scope.
    ///
    /// The element's bounds are transformed by any enclosing
    /// [`transform`](Self::transform) scopes, and its lifetime follows the
    /// enclosing [`scope`](Self::scope) or [`each`](Self::each) item.
    /// A canvas that publishes no child elements keeps its single-leaf
    /// accessibility behavior.
    pub fn accessibility(&mut self, element: AccessibilityElement) {
        let resolved = ResolvedAccessibilityElement::mount(element, &self.shared);
        self.recording.nodes.push(Node::Accessibility(resolved));
    }

    /// Draws `body` clipped to `shape`.
    pub fn clip<S: Shape>(&mut self, shape: impl Into<Operand<S>>, body: impl FnOnce(&mut Self)) {
        let shape = shape_signal(shape);
        let body = self.sub(body);
        self.recording.nodes.push(Node::Clip { shape, body });
    }

    /// Draws `body` under `transform`.
    pub fn transform(
        &mut self,
        transform: impl Into<Operand<Affine2>>,
        body: impl FnOnce(&mut Self),
    ) {
        let transform = transform.into().into_computed();
        let body = self.sub(body);
        if body.may_contain_accessibility() {
            let shared = Rc::downgrade(&self.shared);
            let guard: BoxWatcherGuard = transform.watch(move |_| {
                if let Some(shared) = shared.upgrade()
                    && shared.has_accessibility()
                {
                    shared.mark_accessibility_dirty();
                }
            });
            self.recording.kept.push(Box::new(guard));
        }
        self.recording
            .nodes
            .push(Node::Transform { transform, body });
    }

    /// Draws `body` isolated in `layer`, which composites it as one image
    /// with the layer's opacity and blend mode.
    pub fn layer(&mut self, layer: impl Into<Operand<Layer>>, body: impl FnOnce(&mut Self)) {
        let layer = layer.into().into_computed();
        let body = self.sub(body);
        self.recording.nodes.push(Node::Layer { layer, body });
    }

    /// Records `body` for the current value of `signal`, and records it again
    /// — that region only — on the next frame whenever the signal changes.
    ///
    /// Multiple changes to `signal` between frames coalesce into a single
    /// re-recording during frame preparation, avoiding synchronous reentrancy
    /// inside signal watchers.
    ///
    /// The tool for content whose shape, not just its operands, depends on a
    /// value: a formula re-typeset from its source. Everything else in the
    /// canvas stays as recorded.
    pub fn scope<T: 'static>(
        &mut self,
        signal: impl Into<Operand<T>>,
        body: impl Fn(&mut Self, &T) + 'static,
    ) {
        let signal = signal.into().into_computed();
        let initial = {
            let mut cx = Self::new(Rc::clone(&self.shared));
            signal.with_ref(|value| body(&mut cx, value));
            cx.recording
        };
        let refresh_signal = signal.clone();
        let part = Part::with_refresh(initial, move |shared| {
            let mut cx = Self::new(Rc::clone(shared));
            refresh_signal.with_ref(|value| body(&mut cx, value));
            cx.recording
        });
        let shared = Rc::downgrade(&self.shared);
        let weak = Rc::downgrade(&part);
        let guard: BoxWatcherGuard = signal.watch(move |_| {
            if let (Some(shared), Some(part)) = (shared.upgrade(), weak.upgrade()) {
                part.mark_refresh(&shared);
            }
        });
        self.recording.kept.push(Box::new(guard));
        self.recording.nodes.push(Node::Part(part));
    }

    /// Records `body` once per item of `items`, keyed by `key`.
    ///
    /// When the collection changes, reconciliation is deferred to the next
    /// frame (coalescing multiple changes between frames): an item with a new
    /// key records, an item whose key is gone drops, and moved items reorder —
    /// without recording them again. An item whose value changes under the same
    /// key updates through the `Computed` its body was handed: the operands
    /// bound to it update in place, animated when the collection changed under
    /// an animation.
    ///
    /// Two items sharing a key is a contract violation: the later item is
    /// not recorded.
    pub fn each<T, K>(
        &mut self,
        items: impl Into<Operand<Vec<T>>>,
        key: impl Fn(&T) -> K + 'static,
        body: impl Fn(&mut Self, Computed<T>) + 'static,
    ) where
        T: Clone + PartialEq + 'static,
        K: Eq + Hash + Clone + fmt::Debug + 'static,
    {
        let items = items.into().into_computed();
        let list = Rc::new(Keyed::<T, K> {
            state: RefCell::new(KeyedState {
                entries: Vec::new(),
                container: None,
                installed: Vec::new(),
                removed: Vec::new(),
            }),
            pending: RefCell::new(None),
            stale_queued: Cell::new(false),
            key: Box::new(key),
            body: Box::new(body),
        });
        list.reconcile_change(&Context::from(items.snapshot()), &self.shared);
        let guard: BoxWatcherGuard = {
            let list = Rc::downgrade(&list);
            let shared: Weak<Shared> = Rc::downgrade(&self.shared);
            items.watch(move |change| {
                let (Some(list), Some(shared)) = (list.upgrade(), shared.upgrade()) else {
                    return;
                };
                let was_pending = list.pending.borrow_mut().replace(change).is_some();
                if !was_pending {
                    let list: Rc<dyn Collection> = list;
                    shared.queue_pending(Stale::Each(Rc::downgrade(&list)));
                }
            })
        };
        self.recording.kept.push(Box::new(guard));
        self.recording.nodes.push(Node::Each(list));
    }
}

/// What [`Cx::each`] records for one item.
type ItemBody<T> = dyn Fn(&mut Cx, Computed<T>);

/// One item of a [`Cx::each`]: its key, the signal its body observes, and
/// the part its body recorded.
struct Entry<T: 'static, K> {
    key: K,
    item: SignalCell<T>,
    part: Rc<Part>,
}

struct KeyedState<T: 'static, K> {
    entries: Vec<Entry<T, K>>,
    /// The region the items are installed in, once installed.
    container: Option<Region>,
    /// The keys of the installed item regions, in their installed order.
    installed: Vec<K>,
    /// The installed regions of items that left, to remove.
    removed: Vec<Region>,
}

struct Keyed<T: 'static, K> {
    state: RefCell<KeyedState<T, K>>,
    /// Latest unapplied collection change captured by `items.watch`.
    pending: RefCell<Option<Context<Vec<T>>>>,
    /// Whether this collection is currently queued in `Shared::stale`.
    stale_queued: Cell<bool>,
    key: Box<dyn Fn(&T) -> K>,
    body: Box<ItemBody<T>>,
}

impl<T: Clone + PartialEq + 'static, K: Eq + Hash + Clone + fmt::Debug + 'static> Collection
    for Keyed<T, K>
{
    fn install(&self, recorder: &mut Recorder, record: &mut RecordPart<'_>) {
        self.stale_queued.set(false);
        let mut state = self.state.borrow_mut();
        // Regions installed before belong to a recording that is gone.
        state.removed.clear();
        let container = recorder.region(|recorder| {
            for entry in &state.entries {
                entry.part.install(recorder, record);
            }
        });
        state.container = Some(container);
        state.installed = state
            .entries
            .iter()
            .map(|entry| entry.key.clone())
            .collect();
    }

    fn reconcile(&self, shared: &Rc<Shared>) -> (bool, bool) {
        let Some(change) = self.pending.borrow_mut().take() else {
            return (false, false);
        };
        let had_accessibility = shared.has_accessibility();
        let structural = self.reconcile_change(&change, shared);
        let a11y_changed = structural && (had_accessibility || shared.has_accessibility());
        (structural, a11y_changed)
    }

    fn apply(&self, record: &mut RecordPart<'_>) {
        self.stale_queued.set(false);
        let mut state = self.state.borrow_mut();
        let KeyedState {
            entries,
            container,
            installed,
            removed,
        } = &mut *state;
        let Some(container) = container.as_ref() else {
            return;
        };
        for region in removed.drain(..) {
            region.remove();
        }
        let present: HashSet<&K> = entries
            .iter()
            .filter(|entry| entry.part.handle.borrow().is_some())
            .map(|entry| &entry.key)
            .collect();
        installed.retain(|key| present.contains(key));
        for (index, entry) in entries.iter().enumerate() {
            let handle = entry.part.handle.borrow();
            match handle.as_ref() {
                None => {
                    drop(handle);
                    let region = container.insert(index, |recorder| record(&entry.part, recorder));
                    *entry.part.handle.borrow_mut() = Some(region);
                    installed.insert(index, entry.key.clone());
                }
                Some(region) if installed[index] != entry.key => {
                    let from = installed
                        .iter()
                        .position(|key| *key == entry.key)
                        .expect("`installed` lists the key of every entry that has a region");
                    region.move_to(index);
                    let key = installed.remove(from);
                    installed.insert(index, key);
                }
                Some(_) => {}
            }
        }
    }

    fn visit_parts(&self, visit: &mut dyn FnMut(&Rc<Part>)) {
        for entry in &self.state.borrow().entries {
            visit(&entry.part);
        }
    }

    fn mark_stale_queued(&self) -> bool {
        !self.stale_queued.replace(true)
    }

    fn clear_stale_queued(&self) {
        self.stale_queued.set(false);
    }
}

impl<T: Clone + PartialEq + 'static, K: Eq + Hash + Clone + fmt::Debug + 'static> Keyed<T, K> {
    /// Brings the entries in line with `change`'s items. Returns whether
    /// the structure changed — an insert, a removal or a move.
    fn reconcile_change(&self, change: &Context<Vec<T>>, shared: &Rc<Shared>) -> bool {
        let items = change.value();
        let old_entries = core::mem::take(&mut self.state.borrow_mut().entries);
        let before: Vec<K> = old_entries.iter().map(|entry| entry.key.clone()).collect();
        let mut old: HashMap<K, Entry<T, K>> = old_entries
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        let mut entries = Vec::with_capacity(items.len());
        let mut updates = Vec::new();
        for item in items {
            let key = (self.key)(item);
            if entries.iter().any(|entry: &Entry<T, K>| entry.key == key) {
                contract_violation!(
                    "Cx::each: two items share the key {key:?}; the later item is not recorded"
                );
                continue;
            }
            if let Some(entry) = old.remove(&key) {
                if entry.item.snapshot() != *item {
                    updates.push((entry.item.clone(), item.clone()));
                }
                entries.push(entry);
            } else {
                let cell = SignalCell::new(item.clone());
                let mut cx = Cx::new(Rc::clone(shared));
                (self.body)(&mut cx, Computed::new(cell.clone()));
                entries.push(Entry {
                    key,
                    item: cell,
                    part: Part::new(cx.recording),
                });
            }
        }
        let structural = entries.len() != before.len()
            || entries
                .iter()
                .zip(&before)
                .any(|(entry, key)| entry.key != *key);
        {
            let mut state = self.state.borrow_mut();
            // The regions of items that left are removed at the next update.
            for entry in old.values() {
                if let Some(region) = entry.part.handle.borrow_mut().take() {
                    state.removed.push(region);
                }
            }
            state.entries = entries;
        }
        // Removed items drop outside every borrow: what they kept may observe
        // the canvas.
        drop(old);
        // The changed items update after the entries are in place: their
        // watchers run against the new structure.
        let metadata = change.metadata().clone();
        for (cell, value) in updates {
            cell.set(&Context::new(value, metadata.clone()));
        }
        structural
    }
}
