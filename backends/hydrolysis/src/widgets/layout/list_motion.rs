//! The live motion of one list row: the swipe and reorder displacement of
//! its layer, and the dismiss background a swipe uncovers.
//!
//! A row's displacement is an operand its layer follows, and the dismiss
//! background's one value is the swipe's progress, so a swipe tracking the
//! finger, springing back or a reorder drag sliding rows aside moves live
//! operands and records no row again. Only a swipe or a lift beginning or
//! ending changes what the list lists.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use cherenkov_record::Recorder;
use kurbo::{Affine, Rect, Vec2};
use waterui_animation::animation::Animation;
use waterui_controls::list::SwipeEdge;
use waterui_interaction::interaction::InteractionState;

use crate::renderer::chrome::LiveSource;
use crate::renderer::recording::{LoweredResources, SceneResources};
use crate::theme::live::Operand;
use crate::theme::{Change, CustomPart, Inputs, RealizedCustom};

/// A swipe's progress toward the dismiss threshold: `-1.0..=1.0`, negative
/// toward the physical left edge.
fn swipe_progress(offset: f64, width: f64, threshold: f64) -> f64 {
    let distance = (width * threshold).max(f64::EPSILON);
    (offset / distance).clamp(-1.0, 1.0)
}

/// What a row keeps across renders to move live.
pub struct RowMotion {
    /// The row layer's displacement from its resting place.
    layer: Operand<Affine>,
    /// The swipe's progress the dismiss background reads.
    progress: Cell<f64>,
    /// Whether the row has been swiped: its dismiss background is listed
    /// from then on, until the row leaves the visible window.
    swiping: Cell<bool>,
    /// Whether the row is lifted by a reorder drag.
    lifted: Cell<bool>,
    /// Which logical edge currently has its swipe-action tray revealed.
    revealed_edge: Cell<Option<SwipeEdge>>,
    /// Resting horizontal offset of the revealed swipe-action tray (`0.0` when closed).
    revealed_offset: Cell<f64>,
    /// Current horizontal swipe offset applied to the row layer.
    current_offset: Cell<f64>,
    dismiss: RefCell<Option<Dismiss>>,
}

impl RowMotion {
    pub fn new() -> Self {
        Self {
            layer: Operand::new(Affine::IDENTITY),
            progress: Cell::new(0.0),
            swiping: Cell::new(false),
            lifted: Cell::new(false),
            revealed_edge: Cell::new(None),
            revealed_offset: Cell::new(0.0),
            current_offset: Cell::new(0.0),
            dismiss: RefCell::new(None),
        }
    }

    /// The operand the row's layer follows.
    pub fn layer(&self) -> Operand<Affine> {
        self.layer.clone()
    }

    /// Moves the row to `offset` from its resting place, animated with
    /// `animation` or snapped when `None`.
    pub fn displace(&self, offset: Vec2, animation: Option<&Animation>) {
        self.layer.set(Affine::translate(offset), animation);
    }

    /// The row follows a swipe that has travelled `offset` across a row
    /// `width` wide, dismissing past `threshold` of it.
    ///
    /// Returns whether this began the swipe: the list must record again to
    /// list the row's dismiss background.
    #[must_use]
    pub fn track_swipe(&self, offset: f64, width: f64, threshold: f64) -> bool {
        let prev_offset = self.current_offset.replace(offset);
        let began = !self.swiping.replace(true);
        self.displace(Vec2::new(offset, 0.0), None);
        self.set_progress(swipe_progress(offset, width, threshold), None);
        began || (prev_offset == 0.0 && offset != 0.0) || (prev_offset.signum() != offset.signum())
    }

    /// Reveals custom swipe actions on `edge`, settling the row open at
    /// `offset` under `animation`.
    pub fn reveal_actions(&self, edge: SwipeEdge, offset: f64, animation: &Animation) {
        self.swiping.set(true);
        self.revealed_edge.set(Some(edge));
        self.revealed_offset.set(offset);
        self.current_offset.set(offset);
        self.displace(Vec2::new(offset, 0.0), Some(animation));
        self.set_progress(0.0, Some(animation));
    }

    /// Closes any revealed swipe-action tray and returns the row to rest under
    /// `animation`.
    pub fn close_actions(&self, animation: &Animation) {
        self.swiping.set(false);
        self.revealed_edge.set(None);
        self.revealed_offset.set(0.0);
        self.current_offset.set(0.0);
        self.settle(animation);
    }

    /// The row springs back to rest under `animation`.
    pub fn settle(&self, animation: &Animation) {
        self.current_offset.set(0.0);
        self.displace(Vec2::ZERO, Some(animation));
        self.set_progress(0.0, Some(animation));
    }

    /// The row snaps to rest.
    pub fn rest(&self) {
        self.swiping.set(false);
        self.revealed_edge.set(None);
        self.revealed_offset.set(0.0);
        self.current_offset.set(0.0);
        self.displace(Vec2::ZERO, None);
        self.set_progress(0.0, None);
    }

    /// Which edge currently has its swipe-action tray revealed, if any.
    pub const fn revealed_edge(&self) -> Option<SwipeEdge> {
        self.revealed_edge.get()
    }

    /// Resting horizontal offset of the revealed swipe-action tray (`0.0` when closed).
    pub const fn revealed_offset(&self) -> f64 {
        self.revealed_offset.get()
    }

    /// Current horizontal swipe offset applied to the row layer.
    pub const fn current_offset(&self) -> f64 {
        self.current_offset.get()
    }

    /// Whether the row's dismiss background is listed.
    pub const fn swiping(&self) -> bool {
        self.swiping.get()
    }

    /// Whether a reorder drag lifts the row.
    pub const fn lifted(&self) -> bool {
        self.lifted.get()
    }

    /// Lifts or lowers the row. Returns whether that changed: the list must
    /// record again to paint the row lifted, over the rows it travels past,
    /// or back at rest.
    #[must_use]
    pub const fn set_lifted(&self, lifted: bool) -> bool {
        self.lifted.replace(lifted) != lifted
    }

    fn set_progress(&self, progress: f64, animation: Option<&Animation>) {
        self.progress.set(progress);
        if let Some(dismiss) = &*self.dismiss.borrow() {
            dismiss.source.retarget(progress, animation);
        }
    }

    /// The source listing `part` over `frame`: the one already realized
    /// when it realizes the same part over the same frame, otherwise a
    /// fresh one at the swipe's current progress.
    pub fn dismiss_source(
        &self,
        part: &Rc<dyn CustomPart<f64>>,
        frame: Rect,
    ) -> Rc<dyn LiveSource> {
        let mut dismiss = self.dismiss.borrow_mut();
        let held = dismiss
            .as_ref()
            .filter(|held| std::ptr::addr_eq(Rc::as_ptr(&held.part), Rc::as_ptr(part)))
            .filter(|held| held.source.frame == frame);
        if held.is_none() {
            *dismiss = Some(Dismiss {
                part: Rc::clone(part),
                source: DismissSource::new(part.as_ref(), frame, self.progress.get()),
            });
        }
        Rc::<DismissSource>::clone(
            &dismiss
                .as_ref()
                .expect("the dismiss was just ensured")
                .source,
        )
    }
}

/// A row's realized dismiss background.
struct Dismiss {
    part: Rc<dyn CustomPart<f64>>,
    source: Rc<DismissSource>,
}

/// The dismiss background realized over a frame: its recording, and the
/// operands it reads.
struct DismissSource {
    part: RealizedCustom<f64>,
    frame: Rect,
    progress: Cell<f64>,
    /// The subscriptions to the signals the part's values follow.
    guards: RefCell<Vec<Box<dyn Any>>>,
}

impl DismissSource {
    fn new(part: &dyn CustomPart<f64>, frame: Rect, progress: f64) -> Rc<Self> {
        let part = part.realize(&Inputs::at_rest(
            frame,
            InteractionState::empty(),
            &progress,
        ));
        let source = Rc::new(Self {
            part,
            frame,
            progress: Cell::new(progress),
            guards: RefCell::new(Vec::new()),
        });
        let mut guards: Vec<Box<dyn Any>> = Vec::new();
        for driven in &source.part.drivens {
            let weak: Weak<Self> = Rc::downgrade(&source);
            let target = Rc::downgrade(driven);
            let notify: Rc<dyn Fn(Option<Animation>)> =
                Rc::new(move |animation: Option<Animation>| {
                    if let (Some(source), Some(target)) = (weak.upgrade(), target.upgrade()) {
                        let progress = source.progress.get();
                        target.retarget(
                            &Inputs::at_rest(source.frame, InteractionState::empty(), &progress),
                            Change::Animated(animation.as_ref()),
                        );
                    }
                });
            if let Some(guard) = driven.subscribe(notify) {
                guards.push(guard);
            }
        }
        *source.guards.borrow_mut() = guards;
        source
    }

    /// The swipe's progress became `progress`: the part's operands move
    /// under `animation`, or snap when `None`.
    fn retarget(&self, progress: f64, animation: Option<&Animation>) {
        self.progress.set(progress);
        let inputs = Inputs::at_rest(self.frame, InteractionState::empty(), &progress);
        for driven in &self.part.drivens {
            driven.retarget(&inputs, Change::Animated(animation));
        }
    }
}

impl LiveSource for DismissSource {
    fn record(
        &self,
        recorder: &mut Recorder,
        _resources: &SceneResources,
    ) -> Option<LoweredResources> {
        self.part.record(recorder, self.frame);
        None
    }
}
