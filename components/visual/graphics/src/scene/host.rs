use alloc::sync::Arc;
use core::fmt;

use nami::watcher::BoxWatcherGuard;
use nami::{Computed, Signal};
use waterui_core::layout::{ProposalSize, Size, StretchAxis};
use waterui_core::{Environment, contract_violation};
use waterui_structural_transition::ReduceMotion;

use crate::draw::Instant;

/// Wakes the host for another frame from anywhere: a decoder thread, a
/// browser's compositor callback, a network task, or a mounted scene leaf.
///
/// The backend supplies it to mounted views and GPU content; requesting a
/// redraw while a frame is already scheduled is a no-op. It wakes the same view
/// instance only: a view that a parent rebuild tears down retires its handle,
/// and a later request through that handle redraws nothing.
#[derive(Clone)]
pub struct RedrawHandle(Arc<dyn Fn() + Send + Sync>);

impl fmt::Debug for RedrawHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedrawHandle")
    }
}

impl RedrawHandle {
    /// A handle that runs `wake` on every request.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    /// Asks the host for another frame.
    pub fn request_redraw(&self) {
        (self.0)();
    }
}

/// Asks for a frame whenever `signal` changes, for as long as the returned
/// guard lives.
pub fn invalidate_on_change<S: Signal>(redraw: &RedrawHandle, signal: &S) -> BoxWatcherGuard {
    let redraw = redraw.clone();
    Box::new(signal.watch(move |_| redraw.request_redraw()))
}

/// Reads [`ReduceMotion`] from `env` as a reactive signal, defaulting to
/// `false` when the host has not installed it.
pub fn reduce_motion(env: &Environment) -> Computed<bool> {
    env.get::<ReduceMotion>()
        .map(ReduceMotion::signal)
        .cloned()
        .unwrap_or_else(|| Computed::constant(false))
}

/// The frame a host presents a mounted scene leaf in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneFrame {
    width: f32,
    height: f32,
    scale_factor: f32,
    time: Instant,
}

impl SceneFrame {
    /// Creates a frame descriptor for a box of `width` by `height` logical
    /// points on a surface at `scale_factor` physical pixels per logical point,
    /// presented at `time`.
    #[must_use]
    pub const fn new(width: f32, height: f32, scale_factor: f32, time: Instant) -> Self {
        Self {
            width,
            height,
            scale_factor,
            time,
        }
    }

    /// The width of the box the leaf draws into, in logical points.
    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// The height of the box the leaf draws into, in logical points.
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    /// The size of the box the leaf draws into, in logical points.
    #[must_use]
    pub const fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    /// The physical pixel scale factor of the target surface.
    #[must_use]
    pub const fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// The instant of the presented frame, on the host's frame clock — the
    /// clock every animation of the host samples, which a test harness
    /// advances by pumped frames.
    #[must_use]
    pub const fn time(&self) -> Instant {
        self.time
    }
}

/// Which frames a mounted scene leaf needs after the one it was just presented in.
///
/// Work that ends on its own is finite; work that repeats until it is replaced
/// is perpetual. A host presents the next frame continuously for either; a host
/// that asks whether its scene has come to rest waits for finite work and not
/// for perpetual work, which would otherwise never let it rest.
///
/// Work that steps only at discrete instants (for example, [`Cx::every`](crate::canvas::Cx::every)
/// or [`Cx::after`](crate::canvas::Cx::after)) answers [`Self::At`]: the host
/// stays idle with no display-link frames until that instant arrives, then
/// presents one frame at or after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "every scene host handles each answer; a new answer must fail their build instead of falling into a wildcard arm"
)]
pub enum NextFrame {
    /// No frame: the leaf draws the same until a bound signal invalidates it.
    Idle,
    /// One frame at or after the given instant, with no frames presented before
    /// it: a periodic or one-shot canvas clock waiting for its next step.
    At(Instant),
    /// Another frame, for work that reaches its end: a canvas clock from
    /// `time_until` short of its end, a transition with a known duration.
    Finite,
    /// Another frame, for work with no end: a canvas reading its unbounded
    /// `time`, or a continuous shader paint.
    Perpetual,
}

impl NextFrame {
    /// Whether the leaf asks for the immediate next display frame (continuous
    /// animation).
    ///
    /// Returns `true` only for [`Self::Finite`] and [`Self::Perpetual`], not
    /// for [`Self::At`] or [`Self::Idle`]. Callers that sleep between discrete
    /// updates inspect [`Self::deadline`] (or match on the enum) to schedule a
    /// wake for [`Self::At`].
    #[must_use]
    pub const fn wants_frame(self) -> bool {
        matches!(self, Self::Finite | Self::Perpetual)
    }

    /// The wake deadline when this request is [`Self::At`], or `None` for
    /// [`Self::Idle`], [`Self::Finite`], and [`Self::Perpetual`].
    #[must_use]
    pub const fn deadline(self) -> Option<Instant> {
        match self {
            Self::At(at) => Some(at),
            Self::Idle | Self::Finite | Self::Perpetual => None,
        }
    }

    /// Combines two frame requests, keeping the more urgent one.
    ///
    /// Precedence: `Perpetual > Finite > At(earlier) > Idle`.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Perpetual, _) | (_, Self::Perpetual) => Self::Perpetual,
            (Self::Finite, _) | (_, Self::Finite) => Self::Finite,
            (Self::At(a), Self::At(b)) => Self::At(a.min(b)),
            (Self::At(at), Self::Idle) | (Self::Idle, Self::At(at)) => Self::At(at),
            (Self::Idle, Self::Idle) => Self::Idle,
        }
    }
}

/// What a leaf's `prepare` step did with the host's installed recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "every scene host handles both answers; a new answer must fail their build instead of falling into a wildcard arm"
)]
pub enum SceneUpdate {
    /// No installed recording matches the current target and inputs: the host
    /// records afresh with `record` and installs the result.
    Record,
    /// The installed recording was brought up to date in place, and stays
    /// installed.
    Retained {
        /// The frames the leaf needs next.
        next: NextFrame,
    },
}

/// Fills in the axes a proposal left open from a canvas's intrinsic size.
///
/// - No intrinsic size: the proposal is returned unchanged so the caller's own
///   fallback applies to open axes.
/// - Both axes named and finite: the proposal stands.
/// - Neither axis named (or infinite maximum probes): the natural size.
/// - Exactly one axis named and finite: that axis stands and the other follows
///   the natural aspect ratio.
///
/// A non-finite or non-positive `intrinsic` is a contract violation and is
/// treated as having no natural size.
#[must_use]
pub fn resolve_canvas_proposal(intrinsic: Option<Size>, proposal: ProposalSize) -> ProposalSize {
    let Some(natural) = intrinsic else {
        return proposal;
    };
    if !(natural.width.is_finite()
        && natural.height.is_finite()
        && natural.width > 0.0
        && natural.height > 0.0)
    {
        contract_violation!(
            "Canvas::intrinsic_size must be finite and positive, got {}x{}; the canvas is treated as having no natural size",
            natural.width,
            natural.height
        );
        return proposal;
    }

    let width = proposal.width.filter(|width| width.is_finite());
    let height = proposal.height.filter(|height| height.is_finite());
    match (width, height) {
        (Some(width), Some(height)) => ProposalSize::new(width, height),
        (None, None) => ProposalSize::new(natural.width, natural.height),
        (Some(width), None) => {
            ProposalSize::new(width, scale_across(width, natural.width, natural.height))
        }
        (None, Some(height)) => {
            ProposalSize::new(scale_across(height, natural.height, natural.width), height)
        }
    }
}

fn scale_across(named: f32, natural_along: f32, natural_across: f32) -> f32 {
    natural_across * (named / natural_along)
}

/// Which axes a canvas claims from its container, given its intrinsic size.
#[must_use]
pub const fn canvas_stretch_axis(intrinsic: Option<Size>) -> StretchAxis {
    if intrinsic.is_some() {
        StretchAxis::None
    } else {
        StretchAxis::Both
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use super::{
        Instant, NextFrame, ProposalSize, Size, StretchAxis, canvas_stretch_axis,
        resolve_canvas_proposal,
    };

    const TALL: Option<Size> = Some(Size::new(100.0, 200.0));

    #[test]
    fn next_frame_wants_frame_and_deadline_classify_variants() {
        let at = Instant::now() + Duration::from_millis(250);
        assert!(!NextFrame::Idle.wants_frame());
        assert_eq!(NextFrame::Idle.deadline(), None);

        assert!(!NextFrame::At(at).wants_frame());
        assert_eq!(NextFrame::At(at).deadline(), Some(at));

        assert!(NextFrame::Finite.wants_frame());
        assert_eq!(NextFrame::Finite.deadline(), None);

        assert!(NextFrame::Perpetual.wants_frame());
        assert_eq!(NextFrame::Perpetual.deadline(), None);
    }

    #[test]
    fn next_frame_merge_orders_perpetual_finite_earliest_at_idle() {
        let base = Instant::now();
        let earlier = base + Duration::from_millis(100);
        let later = base + Duration::from_millis(500);

        assert_eq!(NextFrame::Idle.merge(NextFrame::Idle), NextFrame::Idle);
        assert_eq!(
            NextFrame::Idle.merge(NextFrame::At(later)),
            NextFrame::At(later)
        );
        assert_eq!(
            NextFrame::At(later).merge(NextFrame::Idle),
            NextFrame::At(later)
        );
        assert_eq!(
            NextFrame::At(later).merge(NextFrame::At(earlier)),
            NextFrame::At(earlier)
        );
        assert_eq!(
            NextFrame::At(earlier).merge(NextFrame::At(later)),
            NextFrame::At(earlier)
        );
        assert_eq!(
            NextFrame::At(earlier).merge(NextFrame::Finite),
            NextFrame::Finite
        );
        assert_eq!(
            NextFrame::Finite.merge(NextFrame::At(earlier)),
            NextFrame::Finite
        );
        assert_eq!(
            NextFrame::Finite.merge(NextFrame::Perpetual),
            NextFrame::Perpetual
        );
        assert_eq!(
            NextFrame::Perpetual.merge(NextFrame::Finite),
            NextFrame::Perpetual
        );
        assert_eq!(
            NextFrame::At(earlier).merge(NextFrame::Perpetual),
            NextFrame::Perpetual
        );
        assert_eq!(
            NextFrame::Perpetual.merge(NextFrame::At(earlier)),
            NextFrame::Perpetual
        );
    }

    #[test]
    fn sizeless_canvas_is_proposed_unchanged() {
        for proposal in [
            ProposalSize::UNSPECIFIED,
            ProposalSize::ZERO,
            ProposalSize::INFINITY,
            ProposalSize::new(Some(80.0), None),
            ProposalSize::new(None, Some(40.0)),
        ] {
            assert_eq!(resolve_canvas_proposal(None, proposal), proposal);
        }
    }

    #[test]
    fn an_open_proposal_resolves_to_the_natural_size() {
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::UNSPECIFIED),
            ProposalSize::new(100.0, 200.0)
        );
    }

    #[test]
    fn a_named_proposal_stands_on_both_axes() {
        let named = ProposalSize::new(320.0, 40.0);
        assert_eq!(resolve_canvas_proposal(TALL, named), named);
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::ZERO),
            ProposalSize::ZERO
        );
    }

    #[test]
    fn one_named_axis_drives_the_other_by_aspect_ratio() {
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::new(Some(200.0), None)),
            ProposalSize::new(200.0, 400.0)
        );
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::new(None, Some(50.0))),
            ProposalSize::new(25.0, 50.0)
        );
    }

    #[test]
    fn an_unbounded_axis_is_a_maximum_probe_answered_by_the_natural_size() {
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::new(Some(f32::INFINITY), None)),
            ProposalSize::new(100.0, 200.0)
        );
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::INFINITY),
            ProposalSize::new(100.0, 200.0)
        );
        assert_eq!(
            resolve_canvas_proposal(TALL, ProposalSize::new(Some(f32::INFINITY), Some(400.0))),
            ProposalSize::new(200.0, 400.0)
        );
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "must be finite and positive")
    )]
    fn a_degenerate_natural_size_is_no_natural_size() {
        let proposal = ProposalSize::new(Some(30.0), Some(40.0));
        assert_eq!(
            resolve_canvas_proposal(Some(Size::new(0.0, 10.0)), proposal),
            proposal
        );
    }

    #[test]
    fn only_sizeless_canvas_claims_leftover_space() {
        assert_eq!(canvas_stretch_axis(None), StretchAxis::Both);
        assert_eq!(canvas_stretch_axis(TALL), StretchAxis::None);
    }
}
