use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};

use nami::{Signal, SignalExt as _, binding};
use waterui_core::Environment;
use waterui_core::layout::{Point, Rect, Size};
use waterui_layout::Affine2;

use super::names::Names;
use super::paint::affine;
use super::view::{CanvasSession, CanvasView};
use super::{
    Canvas, CanvasSize, Circle, Drawing, ImagePattern, ImageSource, ImageStatus, Layer,
    LinearGradient, Paint, PixelBuffer, PixelFormat, Sampling, StrokeStyle,
};
use crate::Angle;
use crate::color::WorkingColor;
use crate::draw::{self, Content, ContentChange, LayoutSize, Operand};
use crate::host::{NextFrame, RedrawHandle, SceneFrame, SceneUpdate};
use crate::scene::resources::SceneResources;
use crate::scene::resources::tests::{Mount, null_resources, removed_images};

struct MountedCanvas {
    view: CanvasView,
    session: CanvasSession,
    resources: SceneResources,
}

fn mount(canvas: Canvas) -> MountedCanvas {
    let (resources, _events) = null_resources();
    MountedCanvas {
        view: CanvasView::mount(canvas, &Environment::new()),
        session: CanvasSession::new(),
        resources,
    }
}

/// Counts the host passes the canvas asks for.
fn counting_invalidator(scene: &MountedCanvas) -> Arc<AtomicU32> {
    let count = Arc::new(AtomicU32::new(0));
    let invalidator = {
        let count = Arc::clone(&count);
        RedrawHandle::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        })
    };
    scene.view.set_invalidator(Some(invalidator));
    count
}

/// One recording of `scene` against its `Null` engine's table.
fn record(scene: &mut MountedCanvas) -> Content {
    record_sized(scene, 100.0, 50.0, crate::draw::Instant::now())
}

fn record_sized(
    scene: &mut MountedCanvas,
    width: f32,
    height: f32,
    time: crate::draw::Instant,
) -> Content {
    let frame = SceneFrame::new(width, height, 1.0, time);
    Content::record(&LayoutSize::new(), |recorder| {
        scene
            .view
            .record(&mut scene.session, recorder, &scene.resources, frame);
    })
}

/// One frame of a host that keeps `scene`'s recording installed.
fn update(scene: &mut MountedCanvas) -> SceneUpdate {
    update_at(scene, crate::draw::Instant::now())
}

/// One frame presented at `time` by a host that keeps `scene`'s recording
/// installed.
fn update_at(scene: &mut MountedCanvas, time: crate::draw::Instant) -> SceneUpdate {
    scene.view.prepare(
        &mut scene.session,
        &scene.resources,
        SceneFrame::new(100.0, 50.0, 1.0, time),
    )
}

/// The structural edit the installed `content` received since its last
/// change, then its length.
fn edited(content: &mut Content) -> usize {
    let Some(ContentChange::Edit(edit)) = content.take_change() else {
        panic!("a structural change edits the installed recording in place");
    };
    let [_, ..] = edit.splices[..] else {
        panic!("an edit splices the changed region's commands");
    };
    content.len()
}

fn red() -> WorkingColor {
    WorkingColor::new([1.0, 0.0, 0.0, 1.0])
}

fn pixel() -> ImageSource {
    ImageSource::new(PixelBuffer::new(
        1,
        1,
        PixelFormat::Rgba8,
        Vec::from([255, 0, 0, 255]),
    ))
    .expect("a valid one-pixel image")
}

#[test]
fn a_signal_operand_updates_in_place_without_recording_again() {
    let radius = binding(4.0_f32);
    let runs = Rc::new(Cell::new(0));
    let mut scene = mount(Canvas::new({
        let radius = radius.clone();
        let runs = Rc::clone(&runs);
        move |cx| {
            runs.set(runs.get() + 1);
            cx.fill(Rect::from_size(Size::new(10.0, 10.0)), red());
            cx.fill(radius.map(|r| Circle::new(Point::new(5.0, 5.0), r)), red());
        }
    }));
    let invalidations = counting_invalidator(&scene);
    let mut content = record(&mut scene);
    let Some(ContentChange::Replace(_)) = content.take_change() else {
        panic!("the first commit sends the whole list");
    };

    radius.set(8.0);
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a changed operand sends a slot update");
    };
    assert_eq!(updates.len(), 1, "only the circle's shape changes");
    assert_eq!(updates[0].command, 1);
    assert!(matches!(updates[0].value, Operand::Shape(_)));
    assert_eq!(runs.get(), 1, "the closure runs once");
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        0,
        "an operand change records nothing"
    );
}

#[test]
fn an_app_animation_animates_the_operand() {
    let x = binding(0.0_f32);
    let mut scene = mount(Canvas::new({
        let x = x.clone();
        move |cx| {
            let animated = x.with(waterui_animation::animation::Animation::linear(
                core::time::Duration::from_millis(200),
            ));
            cx.transform(animated.map(|x| Affine2::translate(x, 0.0)), |cx| {
                cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red());
            });
        }
    }));
    let mut content = record(&mut scene);
    let _ = content.take_change();
    x.set(100.0);
    assert_eq!(
        content.take_change(),
        None,
        "an animated change waits for the frame that samples it"
    );
    let start = crate::draw::Instant::now();
    assert!(content.sample(start).is_animating());
    assert!(
        content
            .sample(start + core::time::Duration::from_millis(100))
            .is_animating(),
        "half-way through, the operand is still moving"
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a sampled frame sends the operand's interpolated value");
    };
    let Operand::Transform(mid) = updates[0].value else {
        panic!("the transform scope's operand");
    };
    let x = mid.translation().x;
    assert!(x > 10.0 && x < 90.0, "mid-flight translation {x}");
}

#[test]
fn a_theme_independent_paint_signal_updates_its_slot() {
    let color = binding(red());
    let mut scene = mount(Canvas::new({
        let color = color.clone();
        move |cx| cx.fill(Rect::from_size(Size::new(10.0, 10.0)), color)
    }));
    let mut content = record(&mut scene);
    let _ = content.take_change();
    color.set(WorkingColor::WHITE);
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a changed paint sends a slot update");
    };
    assert!(matches!(updates[0].value, Operand::Paint(_)));
}

#[test]
fn a_scope_records_again_alone() {
    let count = binding(2_usize);
    let root_runs = Rc::new(Cell::new(0));
    let scope_runs = Rc::new(Cell::new(0));
    let mut scene = mount(Canvas::new({
        let count = count.clone();
        let (root_runs, scope_runs) = (Rc::clone(&root_runs), Rc::clone(&scope_runs));
        move |cx| {
            root_runs.set(root_runs.get() + 1);
            cx.fill(Rect::from_size(Size::new(10.0, 10.0)), red());
            let scope_runs = Rc::clone(&scope_runs);
            cx.scope(count, move |cx, count: &usize| {
                scope_runs.set(scope_runs.get() + 1);
                for i in 0..*count {
                    #[expect(clippy::cast_precision_loss, reason = "a handful of test circles")]
                    let x = i as f32 * 10.0;
                    cx.fill(Circle::new(Point::new(x, 0.0), 2.0), red());
                }
            });
        }
    }));
    let invalidations = counting_invalidator(&scene);
    let mut content = record(&mut scene);
    assert_eq!(content.len(), 3);
    let _ = content.take_change();

    count.set(4);
    assert_eq!(
        scope_runs.get(),
        1,
        "re-recording is deferred until frame preparation"
    );
    assert_eq!(root_runs.get(), 1, "the closure does not");
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        1,
        "the host is asked for one pass"
    );
    assert_eq!(
        update(&mut scene),
        SceneUpdate::Retained {
            next: NextFrame::Idle
        },
        "the installed recording stays"
    );
    assert_eq!(scope_runs.get(), 2, "the scope records again on prepare");
    assert_eq!(root_runs.get(), 1, "the closure does not");
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        1,
        "prepare asks for no extra pass"
    );
    assert_eq!(edited(&mut content), 5);
}

#[derive(Clone, Debug, PartialEq)]
struct Dot {
    id: u32,
    x: f32,
}

#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "two items share the key"))]
fn each_does_not_record_a_later_item_that_shares_a_key() {
    let dots = binding(Vec::from([
        Dot { id: 1, x: 0.0 },
        Dot { id: 1, x: 10.0 },
        Dot { id: 2, x: 20.0 },
    ]));
    let mut scene = mount(Canvas::new(move |cx| {
        cx.each(
            dots,
            |dot: &Dot| dot.id,
            |cx, dot| {
                cx.fill(
                    dot.map(|dot| Circle::new(Point::new(dot.x, 0.0), 2.0)),
                    red(),
                );
            },
        );
    }));
    assert_eq!(record(&mut scene).len(), 2);
}

#[test]
fn each_records_inserted_keys_only_and_updates_changed_items_in_place() {
    let dots = binding(Vec::from([Dot { id: 1, x: 0.0 }, Dot { id: 2, x: 10.0 }]));
    let item_runs = Rc::new(Cell::new(0));
    let mut scene = mount(Canvas::new({
        let dots = dots.clone();
        let item_runs = Rc::clone(&item_runs);
        move |cx| {
            cx.each(
                dots,
                |dot: &Dot| dot.id,
                move |cx, dot| {
                    item_runs.set(item_runs.get() + 1);
                    cx.fill(
                        dot.map(|dot| Circle::new(Point::new(dot.x, 0.0), 2.0)),
                        red(),
                    );
                },
            );
        }
    }));
    let invalidations = counting_invalidator(&scene);
    let mut content = record(&mut scene);
    assert_eq!(content.len(), 2);
    assert_eq!(item_runs.get(), 2);
    let _ = content.take_change();

    // A changed item under the same key: deferred to prepare, then an in-place slot update.
    dots.set(Vec::from([Dot { id: 1, x: 5.0 }, Dot { id: 2, x: 10.0 }]));
    assert_eq!(item_runs.get(), 2, "a changed item records nothing");
    assert_eq!(invalidations.load(Ordering::Relaxed), 1);
    assert_eq!(
        content.take_change(),
        None,
        "reconciliation waits for prepare"
    );
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(item_runs.get(), 2, "a changed item records nothing");
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("the moved dot updates its slot");
    };
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].command, 0);

    // An inserted key records once on prepare; the others are reused.
    dots.set(Vec::from([
        Dot { id: 1, x: 5.0 },
        Dot { id: 3, x: 20.0 },
        Dot { id: 2, x: 10.0 },
    ]));
    assert_eq!(item_runs.get(), 2, "insertion waits for prepare");
    assert_eq!(invalidations.load(Ordering::Relaxed), 2);
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(item_runs.get(), 3, "only the new key records");
    assert_eq!(edited(&mut content), 3);

    // A move reorders without recording; a removal drops.
    dots.set(Vec::from([Dot { id: 2, x: 10.0 }, Dot { id: 1, x: 5.0 }]));
    assert_eq!(item_runs.get(), 3, "a move and a removal record nothing");
    assert_eq!(invalidations.load(Ordering::Relaxed), 3);
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(item_runs.get(), 3, "a move and a removal record nothing");
    assert_eq!(edited(&mut content), 2);

    // The moved item's subscription follows it to its new index.
    dots.set(Vec::from([Dot { id: 2, x: 10.0 }, Dot { id: 1, x: 7.0 }]));
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("the moved dot still updates its slot in place");
    };
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].command, 1, "dot 1 now draws second");
}

#[test]
fn kept_values_drop_with_their_region() {
    struct Probe(Rc<Cell<bool>>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    let shown = binding(true);
    let dropped = Rc::new(Cell::new(false));
    let mut scene = mount(Canvas::new({
        let shown = shown.clone();
        let dropped = Rc::clone(&dropped);
        move |cx| {
            cx.scope(shown, move |cx, shown: &bool| {
                if *shown {
                    cx.keep(Probe(Rc::clone(&dropped)));
                }
            });
        }
    }));
    let _content = record(&mut scene);
    assert!(!dropped.get());
    shown.set(false);
    assert!(
        !dropped.get(),
        "scope re-recording is deferred until frame preparation"
    );
    let _ = update(&mut scene);
    assert!(dropped.get(), "the region that kept it recorded again");
    drop(scene);
}

#[test]
fn scope_coalesces_multiple_writes_between_frames() {
    let count = binding(1_usize);
    let scope_runs = Rc::new(Cell::new(0));
    let mut scene = mount(Canvas::new({
        let count = count.clone();
        let scope_runs = Rc::clone(&scope_runs);
        move |cx| {
            cx.fill(Rect::from_size(Size::new(10.0, 10.0)), red());
            let scope_runs = Rc::clone(&scope_runs);
            cx.scope(count, move |cx, count: &usize| {
                scope_runs.set(scope_runs.get() + 1);
                for i in 0..*count {
                    #[expect(clippy::cast_precision_loss, reason = "a handful of test circles")]
                    let x = i as f32 * 10.0;
                    cx.fill(Circle::new(Point::new(x, 0.0), 2.0), red());
                }
            });
        }
    }));
    let invalidations = counting_invalidator(&scene);
    let mut content = record(&mut scene);
    assert_eq!(content.len(), 2);
    assert_eq!(scope_runs.get(), 1);
    let _ = content.take_change();

    count.set(3);
    count.set(7);
    count.set(4);
    assert_eq!(
        scope_runs.get(),
        1,
        "burst writes must not run the scope body synchronously"
    );
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        1,
        "burst writes coalesce into one invalidation"
    );

    assert_eq!(
        update(&mut scene),
        SceneUpdate::Retained {
            next: NextFrame::Idle
        }
    );
    assert_eq!(
        scope_runs.get(),
        2,
        "all writes between frames coalesce into a single body invocation"
    );
    assert_eq!(edited(&mut content), 5);
}

#[test]
fn scope_defers_body_to_avoid_synchronous_reentrancy() {
    let trigger = binding::<u32>(0_u32);
    let shared_state = Rc::new(core::cell::RefCell::new(1_usize));
    let observed = Rc::new(Cell::new(0_usize));
    let mut scene = mount(Canvas::new({
        let trigger = trigger.clone();
        let shared_state = Rc::clone(&shared_state);
        let observed = Rc::clone(&observed);
        move |cx| {
            let shared_state = Rc::clone(&shared_state);
            let observed = Rc::clone(&observed);
            cx.scope(trigger, move |cx, _: &u32| {
                let count = *shared_state.borrow();
                observed.set(count);
                for _ in 0..count {
                    cx.fill(Rect::from_size(Size::new(4.0, 4.0)), red());
                }
            });
        }
    }));
    let mut content = record(&mut scene);
    assert_eq!(observed.get(), 1);
    let _ = content.take_change();

    // Writing the watched signal while holding a mutable borrow on state shared
    // with the scope closure must not reenter the closure or panic.
    {
        let mut state = shared_state.borrow_mut();
        *state = 3;
        trigger.set(1);
        assert_eq!(observed.get(), 1);
    }

    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(observed.get(), 3);
    assert_eq!(edited(&mut content), 3);
}

#[test]
fn each_coalesces_multiple_writes_and_preserves_animation_metadata() {
    let dots = binding(Vec::from([Dot { id: 1, x: 0.0 }]));
    let item_runs = Rc::new(Cell::new(0));
    let mut scene = mount(Canvas::new({
        let dots = dots.clone();
        let item_runs = Rc::clone(&item_runs);
        move |cx| {
            let animated = dots.with(waterui_animation::animation::Animation::linear(
                core::time::Duration::from_millis(200),
            ));
            cx.each(
                animated,
                |dot: &Dot| dot.id,
                move |cx, dot| {
                    item_runs.set(item_runs.get() + 1);
                    cx.transform(dot.map(|dot| Affine2::translate(dot.x, 0.0)), |cx| {
                        cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red());
                    });
                },
            );
        }
    }));
    let invalidations = counting_invalidator(&scene);
    let mut content = record(&mut scene);
    assert_eq!(item_runs.get(), 1);
    let _ = content.take_change();

    // A transient key inserted then dropped before prepare is never recorded;
    // the surviving key receives the latest animated value on prepare.
    dots.set(Vec::from([Dot { id: 1, x: 25.0 }, Dot { id: 99, x: 50.0 }]));
    dots.set(Vec::from([Dot { id: 1, x: 100.0 }]));
    assert_eq!(
        item_runs.get(),
        1,
        "burst writes must not run item bodies synchronously"
    );
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        1,
        "burst writes coalesce into one invalidation"
    );

    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(
        item_runs.get(),
        1,
        "transient key was coalesced away before reconciliation"
    );
    assert_eq!(
        content.take_change(),
        None,
        "animated item update waits for sampling"
    );
    let start = crate::draw::Instant::now();
    assert!(content.sample(start).is_animating());
    assert!(
        content
            .sample(start + core::time::Duration::from_millis(100))
            .is_animating(),
        "mid-flight item animation must preserve the collection change's animation metadata"
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a sampled frame sends the interpolated item transform");
    };
    let Operand::Transform(mid) = updates[0].value else {
        panic!("the item's transform operand");
    };
    let x = mid.translation().x;
    assert!(x > 10.0 && x < 90.0, "mid-flight translation {x}");
}

#[test]
fn writes_between_mount_and_first_record_are_applied_before_installing() {
    struct Probe(Rc<Cell<bool>>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let count = binding(1_usize);
    let dots = binding(Vec::from([Dot { id: 1, x: 0.0 }]));
    let scope_runs = Rc::new(Cell::new(0));
    let item_runs = Rc::new(Cell::new(0));
    let dropped_initial = Rc::new(Cell::new(false));
    let mut scene = mount(Canvas::new({
        let count = count.clone();
        let dots = dots.clone();
        let scope_runs = Rc::clone(&scope_runs);
        let item_runs = Rc::clone(&item_runs);
        let dropped_initial = Rc::clone(&dropped_initial);
        move |cx| {
            let scope_runs = Rc::clone(&scope_runs);
            let dropped_initial = Rc::clone(&dropped_initial);
            cx.scope(count, move |cx, count: &usize| {
                scope_runs.set(scope_runs.get() + 1);
                if *count == 1 {
                    cx.keep(Probe(Rc::clone(&dropped_initial)));
                }
                for _ in 0..*count {
                    cx.fill(Rect::from_size(Size::new(2.0, 2.0)), red());
                }
            });
            let item_runs = Rc::clone(&item_runs);
            cx.each(
                dots,
                |dot: &Dot| dot.id,
                move |cx, dot| {
                    item_runs.set(item_runs.get() + 1);
                    cx.fill(
                        dot.map(|dot| Circle::new(Point::new(dot.x, 0.0), 2.0)),
                        red(),
                    );
                },
            );
        }
    }));

    // Mutate both before the first `record`.
    count.set(2);
    count.set(3);
    dots.set(Vec::from([Dot { id: 1, x: 1.0 }, Dot { id: 2, x: 2.0 }]));
    assert_eq!(scope_runs.get(), 1);
    assert_eq!(item_runs.get(), 1);
    assert!(!dropped_initial.get());

    let mut content = record(&mut scene);
    assert_eq!(scope_runs.get(), 2);
    assert_eq!(item_runs.get(), 2);
    assert!(dropped_initial.get());
    assert_eq!(
        content.len(),
        5,
        "initial record must install the flushed scope (3) and each (2) commands"
    );
    let _ = content.take_change();

    // Subsequent updates still invalidate and edit in place (stale flags were reset on record).
    let invalidations = counting_invalidator(&scene);
    count.set(1);
    assert_eq!(invalidations.load(Ordering::Relaxed), 1);
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(edited(&mut content), 3);
}

#[test]
fn nested_scope_inside_each_settles_in_same_frame() {
    let dots = binding(Vec::from([Dot { id: 1, x: 1.0 }]));
    let mut scene = mount(Canvas::new({
        let dots = dots.clone();
        move |cx| {
            cx.each(
                dots,
                |dot: &Dot| dot.id,
                |cx, dot| {
                    cx.scope(dot.map(|d| d.x > 5.0), |cx, large: &bool| {
                        let count = if *large { 3 } else { 1 };
                        for _ in 0..count {
                            cx.fill(Rect::from_size(Size::new(2.0, 2.0)), red());
                        }
                    });
                },
            );
        }
    }));
    let mut content = record(&mut scene);
    assert_eq!(content.len(), 1);
    let _ = content.take_change();

    dots.set(Vec::from([Dot { id: 1, x: 10.0 }]));
    assert!(matches!(update(&mut scene), SceneUpdate::Retained { .. }));
    assert_eq!(
        edited(&mut content),
        3,
        "inner scope triggered by each item update must settle in the same prepare pass"
    );
}

#[test]
fn a_drawing_is_send_and_replays_on_a_new_engine() {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<Drawing>();
    let image = pixel();
    let drawing = std::thread::spawn({
        let image = image.clone();
        move || {
            Drawing::record(Size::new(4.0, 4.0), |cx| {
                cx.fill(Rect::from_size(Size::new(4.0, 4.0)), red());
                cx.image_sampled(
                    &image,
                    Rect::from_size(Size::new(4.0, 4.0)),
                    Sampling::Nearest,
                );
                cx.layer(Layer::opacity(0.5), |cx| {
                    cx.stroke(
                        Circle::new(Point::new(2.0, 2.0), 1.0),
                        &StrokeStyle::new(1.0),
                        WorkingColor::WHITE,
                    );
                });
            })
        }
    })
    .join()
    .expect("recording off the main thread");
    let mut scene = mount(Canvas::from(drawing));
    assert_eq!(
        scene.view.intrinsic_size().snapshot(),
        Some(Size::new(4.0, 4.0))
    );
    assert_eq!(image.status().snapshot(), ImageStatus::Pending);

    let first = Mount::new();
    let report = first.frame_canvas(&mut scene.view, &mut scene.session);
    assert_eq!(report.drawn.len(), 1, "the drawing draws its image");
    assert_eq!(image.status().snapshot(), ImageStatus::Ready);

    // A replacement engine: the session binds to the new target and registers again on its own.
    let second = Mount::new();
    let report = second.frame_canvas(&mut scene.view, &mut scene.session);
    assert_eq!(report.drawn.len(), 1, "the new engine draws the image too");
    assert!(
        report
            .events
            .iter()
            .any(|event| matches!(event, cherenkov::testing::Event::AddImage(_))),
        "the image is registered on the new engine: {:?}",
        report.events
    );
}

#[test]
fn an_image_is_held_while_drawn_and_released_after() {
    let shown = binding(true);
    let image = pixel();
    let mut scene = mount(Canvas::new({
        let shown = shown.clone();
        move |cx| {
            cx.scope(shown, move |cx, shown: &bool| {
                if *shown {
                    cx.fill(
                        Rect::from_size(Size::new(8.0, 8.0)),
                        ImagePattern::new(image.clone()),
                    );
                }
            });
        }
    }));
    let host = Mount::new();
    let first = host.frame_canvas(&mut scene.view, &mut scene.session);
    assert!(!first.retained, "the first frame installs the canvas");
    assert_eq!(removed_images(&first.events), Vec::new());
    // Presented again: the installed recording stays, nothing released.
    let again = host.frame_canvas(&mut scene.view, &mut scene.session);
    assert!(again.retained);
    assert_eq!(removed_images(&again.events), Vec::new());

    shown.set(false);
    let after = host.frame_canvas(&mut scene.view, &mut scene.session);
    assert!(
        after.retained,
        "the scope's region is recorded again in place"
    );
    assert_eq!(
        removed_images(&after.events).len(),
        1,
        "the image is released once no installed recording names it: {:?}",
        after.events
    );
}

#[test]
fn time_advances_only_while_observed() {
    let mut idle = mount(Canvas::new(|cx| {
        cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red());
    }));
    let frame = SceneFrame::new(1.0, 1.0, 1.0, crate::draw::Instant::now());
    let mut animating = NextFrame::Perpetual;
    let _ = Content::record(&LayoutSize::new(), |recorder| {
        animating = idle
            .view
            .record(&mut idle.session, recorder, &idle.resources, frame);
    });
    assert_eq!(
        animating,
        NextFrame::Idle,
        "a canvas that does not read time asks for no frame"
    );

    let mut clocked = mount(Canvas::new(|cx| {
        let time = cx.time();
        cx.transform(
            time.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let _ = Content::record(&LayoutSize::new(), |recorder| {
        animating = clocked
            .view
            .record(&mut clocked.session, recorder, &clocked.resources, frame);
    });
    assert_eq!(
        animating,
        NextFrame::Perpetual,
        "a canvas bound to time asks for every next frame, with no end"
    );
}

#[test]
fn time_is_the_presented_frames_clock() {
    let mut scene = mount(Canvas::new(|cx| {
        let time = cx.time();
        cx.transform(
            time.map(|t| Affine2::translate(t.as_secs_f32() * 1000.0, 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let start = crate::draw::Instant::now();
    // The first frame mounts the clock at its own instant, then records.
    assert_eq!(update_at(&mut scene, start), SceneUpdate::Record);
    let mut content = record_sized(&mut scene, 100.0, 50.0, start);
    let _ = content.take_change();

    assert_eq!(
        update_at(&mut scene, start + core::time::Duration::from_millis(48)),
        SceneUpdate::Retained {
            next: NextFrame::Perpetual
        },
        "a canvas bound to time keeps asking for frames, with no end"
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a presented frame updates the time operand in place");
    };
    let Operand::Transform(moved) = updates[0].value else {
        panic!("the transform scope's operand");
    };
    let x = moved.translation().x;
    assert!(
        (x - 48.0).abs() < 1e-3,
        "48 ms after mounting, time reads 48 ms: {x}"
    );
}

#[test]
fn time_until_holds_at_its_end_and_stops_asking_for_frames() {
    let end = core::time::Duration::from_millis(100);
    let mut scene = mount(Canvas::new(move |cx| {
        let time = cx.time_until(end);
        cx.transform(
            time.map(|t| Affine2::translate(t.as_secs_f32() * 1000.0, 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let start = crate::draw::Instant::now();
    assert_eq!(update_at(&mut scene, start), SceneUpdate::Record);
    let mut content = record_sized(&mut scene, 100.0, 50.0, start);
    let _ = content.take_change();

    assert_eq!(
        update_at(&mut scene, start + core::time::Duration::from_millis(48)),
        SceneUpdate::Retained {
            next: NextFrame::Finite
        },
        "before its end the clock keeps asking for frames, toward an end"
    );
    let _ = content.take_change();
    assert_eq!(
        update_at(&mut scene, start + core::time::Duration::from_millis(500)),
        SceneUpdate::Retained {
            next: NextFrame::Idle
        },
        "at its end the clock stops asking for frames"
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("the last frame updates the time operand in place");
    };
    let Operand::Transform(held) = updates[0].value else {
        panic!("the transform scope's operand");
    };
    assert!(
        (held.translation().x - 100.0).abs() < 1e-3,
        "the clock holds at its end, not at the frame's time: {}",
        held.translation().x
    );
}

#[test]
fn size_follows_the_box() {
    let seen = Rc::new(Cell::new(Size::zero()));
    let mut scene = mount(Canvas::new({
        let seen = Rc::clone(&seen);
        move |cx| {
            let size = cx.size();
            cx.keep(size.watch(move |change| seen.set(*change.value())));
        }
    }));
    let _ = record(&mut scene);
    assert_eq!(seen.get(), Size::new(100.0, 50.0));
}

#[test]
fn scale_factor_follows_host_frames() {
    let seen = Rc::new(Cell::new(0.0_f32));
    let mut scene = mount(Canvas::new({
        let seen = Rc::clone(&seen);
        move |cx| {
            let scale = cx.scale_factor();
            seen.set(scale.snapshot());
            cx.keep(scale.watch(move |change| seen.set(*change.value())));
        }
    }));
    let _ = Content::record(&LayoutSize::new(), |recorder| {
        scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 2.0, crate::draw::Instant::now()),
        );
    });
    assert!((seen.get() - 2.0).abs() < f32::EPSILON);

    let _ = scene.view.prepare(
        &mut scene.session,
        &scene.resources,
        SceneFrame::new(100.0, 50.0, 3.0, crate::draw::Instant::now()),
    );
    assert!((seen.get() - 3.0).abs() < f32::EPSILON);
}

#[test]
fn reduce_motion_tracks_environment_signal() {
    use waterui_structural_transition::ReduceMotion;

    let reduced = binding(false);
    let mut env = Environment::new();
    env.insert(ReduceMotion::new(reduced.clone()));

    let seen = Rc::new(Cell::new(false));
    let seen_cb = Rc::clone(&seen);
    let _view = CanvasView::mount(
        Canvas::new(move |cx| {
            let signal = cx.reduce_motion();
            seen_cb.set(signal.snapshot());
            let seen_watch = Rc::clone(&seen_cb);
            cx.keep(signal.watch(move |change| seen_watch.set(*change.value())));
        }),
        &env,
    );
    assert!(!seen.get());
    reduced.set(true);
    assert!(seen.get());
    reduced.set(false);
    assert!(!seen.get());
}

#[cfg(feature = "text")]
mod text {
    use alloc::rc::Rc;
    use core::cell::{Cell, RefCell};

    use nami::binding;
    use waterui_core::layout::{HorizontalAlignment, Point, Size};
    use waterui_text::styled::StyledStr;

    use super::{Canvas, ContentChange, Operand, Ordering, counting_invalidator, mount};
    use crate::backend::{Handle, ResourceHandle, TextBackend, TextRegistration, TextRequest};
    use crate::canvas::TextPlacement;
    use crate::draw::{Content, LayoutSize, ResourceError, TextLayoutId};
    use crate::host::{NextFrame, SceneFrame, SceneUpdate};
    use crate::scene::resources::tests::null_resources;

    /// A registration naming a layout the test made up.
    struct Layout(TextLayoutId);

    impl ResourceHandle for Layout {
        type Id = TextLayoutId;

        fn id(&self) -> TextLayoutId {
            self.0
        }
    }

    /// A text registry that lays every text out as a 40 by 10 box and
    /// remembers what it was asked.
    #[derive(Default)]
    struct Fake {
        asked: RefCell<Vec<(HorizontalAlignment, Option<f32>, String)>>,
        next: Cell<u64>,
    }

    impl TextBackend for Fake {
        fn register_text(
            &self,
            request: TextRequest,
        ) -> Result<Option<TextRegistration>, ResourceError> {
            let text = request.text().to_plain().to_string();
            let placement = request.placement();
            self.asked
                .borrow_mut()
                .push((placement.alignment(), placement.get_width(), text));
            self.next.set(self.next.get() + 1);
            Ok(Some(TextRegistration::new(
                Handle::new(Layout(TextLayoutId::new(self.next.get()))),
                Size::new(40.0, 10.0),
            )))
        }
    }

    fn text(string: &str) -> StyledStr {
        StyledStr::plain(String::from(string))
    }

    #[test]
    fn a_moved_origin_moves_the_laid_out_text_without_laying_it_out_again() {
        let placement =
            binding(TextPlacement::at(Point::new(50.0, 5.0)).aligned(HorizontalAlignment::Center));
        let mut scene = mount(Canvas::new({
            let placement = placement.clone();
            move |cx| cx.text(text("hello"), placement)
        }));
        let invalidations = counting_invalidator(&scene);
        let (resources, _events) = null_resources();
        let fake = Rc::new(Fake::default());
        resources.set_text(Rc::clone(&fake));
        let frame = SceneFrame::new(100.0, 50.0, 1.0, crate::draw::Instant::now());
        let mut content = Content::record(&LayoutSize::new(), |recorder| {
            scene
                .view
                .record(&mut scene.session, recorder, &resources, frame);
        });
        let _ = content.take_change();

        placement
            .set(TextPlacement::at(Point::new(70.0, 8.0)).aligned(HorizontalAlignment::Center));
        let Some(ContentChange::Update(updates)) = content.take_change() else {
            panic!("a moved origin updates the transform in place");
        };
        let Operand::Transform(moved) = updates[0].value else {
            panic!("the text's transform");
        };
        // Centre-aligned: the 40 point box's centre sits on the origin.
        assert_eq!((moved.translation().x, moved.translation().y), (50.0, 8.0));
        assert_eq!(fake.asked.borrow().len(), 1, "one layout, never redone");
        assert_eq!(invalidations.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_new_width_or_text_lays_the_text_out_again() {
        let words = binding(text("one"));
        let placement = binding(TextPlacement::at(Point::new(0.0, 0.0)));
        let mut scene = mount(Canvas::new({
            let (words, placement) = (words.clone(), placement.clone());
            move |cx| cx.text(words, placement)
        }));
        let invalidations = counting_invalidator(&scene);
        let (resources, _events) = null_resources();
        let fake = Rc::new(Fake::default());
        let frame = || SceneFrame::new(100.0, 50.0, 1.0, crate::draw::Instant::now());
        resources.set_text(Rc::clone(&fake));
        let _content = Content::record(&LayoutSize::new(), |recorder| {
            scene
                .view
                .record(&mut scene.session, recorder, &resources, frame());
        });

        placement.set(TextPlacement::at(Point::new(0.0, 0.0)).width(24.0));
        assert_eq!(
            invalidations.load(Ordering::Relaxed),
            1,
            "a new width asks for a pass"
        );
        assert_eq!(
            scene.view.prepare(&mut scene.session, &resources, frame()),
            SceneUpdate::Retained {
                next: NextFrame::Idle
            }
        );
        words.set(text("two"));
        assert_eq!(
            invalidations.load(Ordering::Relaxed),
            2,
            "a new text asks for a pass"
        );
        let _ = scene.view.prepare(&mut scene.session, &resources, frame());

        let asked = fake.asked.borrow();
        let seen: Vec<_> = asked
            .iter()
            .map(|(_, width, text)| (*width, text.as_str()))
            .collect();
        assert_eq!(
            seen,
            [(None, "one"), (Some(24.0), "one"), (Some(24.0), "two")]
        );
    }

    #[test]
    fn a_target_without_a_text_stack_leaves_canvas_text_undrawn() {
        let mut scene = mount(Canvas::new(|cx| {
            cx.text(text("hello"), TextPlacement::at(Point::new(0.0, 0.0)));
        }));
        let (resources, _events) = null_resources();
        let frame = SceneFrame::new(100.0, 50.0, 1.0, crate::draw::Instant::now());
        let content = Content::record(&LayoutSize::new(), |recorder| {
            scene
                .view
                .record(&mut scene.session, recorder, &resources, frame);
        });
        assert_eq!(content.len(), 0);
    }
}

#[test]
fn canvas_size_before_mounting_reports_the_built_size() {
    let size = CanvasSize::new();
    let canvas = Canvas::new(|_| {}).sized_by(size.clone());
    let size = size.signal();
    assert_eq!(size.snapshot(), Size::zero(), "no layout has run yet");
    let mut scene = mount(canvas);
    let _ = record(&mut scene);
    assert_eq!(size.snapshot(), Size::new(100.0, 50.0));
    let _ = update(&mut scene);
    assert_eq!(size.snapshot(), Size::new(100.0, 50.0));
}

#[test]
fn canvas_size_follows_a_resize() {
    let size = CanvasSize::new();
    let canvas = Canvas::new(|_| {}).sized_by(size.clone());
    let size = size.signal();
    let seen = Rc::new(Cell::new(Size::zero()));
    let _guard = size.watch({
        let seen = Rc::clone(&seen);
        move |change| seen.set(*change.value())
    });
    let mut scene = mount(canvas);
    let _ = record(&mut scene);
    assert_eq!(seen.get(), Size::new(100.0, 50.0));

    let _ = record_sized(&mut scene, 200.0, 80.0, crate::draw::Instant::now());
    assert_eq!(size.snapshot(), Size::new(200.0, 80.0));
    assert_eq!(seen.get(), Size::new(200.0, 80.0));
}

#[test]
fn canvas_size_is_the_signal_the_closure_reads() {
    let inside = Rc::new(Cell::new(Size::zero()));
    let size = CanvasSize::new();
    let canvas = Canvas::new({
        let inside = Rc::clone(&inside);
        move |cx| {
            let size = cx.size();
            cx.keep(size.watch(move |change| inside.set(*change.value())));
        }
    })
    .sized_by(size.clone());
    let size = size.signal();
    let mut scene = mount(canvas);
    let _ = record(&mut scene);
    assert_eq!(inside.get(), size.snapshot());
    assert_eq!(inside.get(), Size::new(100.0, 50.0));
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "second canvas")]
fn a_canvas_size_given_to_two_mounted_canvases_is_reported() {
    let size = CanvasSize::new();
    let _first = mount(Canvas::new(|_| {}).sized_by(size.clone()));
    let _second = mount(Canvas::new(|_| {}).sized_by(size));
}

#[test]
fn a_canvas_size_can_be_given_again_after_its_canvas_unmounts() {
    let size = CanvasSize::new();
    let first = mount(Canvas::new(|_| {}).sized_by(size.clone()));
    drop(first);
    let mut second = mount(Canvas::new(|_| {}).sized_by(size.clone()));
    let _ = record(&mut second);
    assert_eq!(size.signal().snapshot(), Size::new(100.0, 50.0));
}

fn skew() -> Affine2 {
    Affine2::new(2.0, 0.5, -0.5, 1.0, 3.0, 4.0)
}

#[test]
fn a_transformed_paint_lowers_to_a_transformed_draw_paint() {
    let gradient = LinearGradient::new(Point::new(0.0, 0.0), Point::new(10.0, 0.0));
    let paint = Paint::from(gradient.clone()).transformed(skew());
    let lowered = paint
        .lower(&Names::default())
        .expect("a gradient needs no resource");
    let draw::Paint::Transformed(lowered) = lowered else {
        panic!("a transformed paint lowers to a transformed draw paint");
    };
    assert_eq!(lowered.transform, affine(skew()));
    assert_eq!(
        *lowered.paint,
        Paint::from(gradient)
            .lower(&Names::default())
            .expect("a gradient needs no resource")
    );
}

#[test]
fn the_identity_transform_leaves_a_paint_alone() {
    let paint = Paint::from(red());
    assert_eq!(paint.clone().transformed(Affine2::IDENTITY), paint);
}

#[test]
fn transforming_a_transformed_paint_nests_it() {
    let inner = Affine2::scale(2.0, 3.0);
    let outer = Affine2::rotate(Angle::radians(0.5));
    let paint = Paint::from(red()).transformed(inner).transformed(outer);
    let draw::Paint::Transformed(lowered) = paint.lower(&Names::default()).expect("a colour")
    else {
        panic!("a transformed paint lowers to a transformed draw paint");
    };
    assert_eq!(lowered.transform, affine(outer));
    let draw::Paint::Transformed(nested) = &*lowered.paint else {
        panic!("the earlier transform stays inside");
    };
    assert_eq!(nested.transform, affine(inner));
}

#[test]
fn a_transformed_image_pattern_is_still_registered() {
    let image = pixel();
    let mut scene = mount(Canvas::new({
        move |cx| {
            cx.fill(
                Rect::from_size(Size::new(8.0, 8.0)),
                Paint::from(ImagePattern::new(image)).transformed(skew()),
            );
        }
    }));
    let report = Mount::new().frame_canvas(&mut scene.view, &mut scene.session);
    assert!(
        report
            .events
            .iter()
            .any(|event| matches!(event, cherenkov::testing::Event::AddImage(_))),
        "the image under the transform is registered: {:?}",
        report.events
    );
}

#[cfg(feature = "image-decode")]
#[test]
fn image_source_decodes_png_bytes_and_rejects_corrupt_input() {
    use image::ExtendedColorType;
    use image::ImageEncoder as _;
    use image::codecs::png::PngEncoder;

    use crate::canvas::ImageDecodeError;

    let mut png = Vec::new();
    let rgba: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 255, 128,
    ];
    PngEncoder::new(&mut png)
        .write_image(&rgba, 2, 2, ExtendedColorType::Rgba8)
        .expect("test PNG encodes");

    let decoded = ImageSource::decode(&png).expect("valid PNG decodes into ImageSource");
    assert_eq!(decoded.width(), 2);
    assert_eq!(decoded.height(), 2);

    let via_try_from =
        ImageSource::try_from(png.as_slice()).expect("TryFrom<&[u8]> decodes valid PNG");
    assert_eq!(via_try_from.width(), 2);
    assert_eq!(via_try_from.height(), 2);

    let err = ImageSource::decode(b"not an image").expect_err("corrupt bytes fail to decode");
    assert!(matches!(err, ImageDecodeError::Decode(_)));
}

#[cfg(feature = "input")]
#[test]
fn canvas_without_input_handler_declines_input_events_and_caret() {
    let scene = mount(Canvas::new(|_cx| {}));
    assert!(!scene.view.wants_input_events());
    assert_eq!(scene.view.ime_caret(), None);
    assert_eq!(scene.view.cursor_style(), None);
}

#[cfg(feature = "input")]
#[test]
fn canvas_cursor_style_updates_on_pointer_position_and_modifiers() {
    use core::cell::{Cell, RefCell};
    use waterui_interaction::cursor::CursorStyle;

    use crate::input::{Modifiers, SurfaceInputEvent};

    let pointer = Rc::new(RefCell::new(draw::kurbo::Point::ZERO));
    let ctrl_held = Rc::new(Cell::new(false));

    let scene = mount(
        Canvas::new(|_cx| {})
            .on_input({
                let pointer = Rc::clone(&pointer);
                let ctrl_held = Rc::clone(&ctrl_held);
                move |event| match event {
                    SurfaceInputEvent::PointerMove { position } => {
                        *pointer.borrow_mut() = *position;
                    }
                    SurfaceInputEvent::Modifiers(modifiers) => {
                        ctrl_held.set(modifiers.contains(Modifiers::CONTROL));
                    }
                    _ => {}
                }
            })
            .on_cursor_style({
                let pointer = Rc::clone(&pointer);
                let ctrl_held = Rc::clone(&ctrl_held);
                move || {
                    let pos = *pointer.borrow();
                    if pos.x >= 20.0 && pos.x <= 80.0 && pos.y >= 10.0 && pos.y <= 30.0 {
                        Some(if ctrl_held.get() {
                            CursorStyle::PointingHand
                        } else {
                            CursorStyle::IBeam
                        })
                    } else {
                        None
                    }
                }
            }),
    );

    assert_eq!(scene.view.cursor_style(), None);

    let _ = scene.view.input(&SurfaceInputEvent::PointerMove {
        position: draw::kurbo::Point::new(40.0, 20.0),
    });
    assert_eq!(scene.view.cursor_style(), Some(CursorStyle::IBeam));

    let _ = scene
        .view
        .input(&SurfaceInputEvent::Modifiers(Modifiers::CONTROL));
    assert_eq!(scene.view.cursor_style(), Some(CursorStyle::PointingHand));

    let _ = scene
        .view
        .input(&SurfaceInputEvent::Modifiers(Modifiers::empty()));
    assert_eq!(scene.view.cursor_style(), Some(CursorStyle::IBeam));

    let _ = scene.view.input(&SurfaceInputEvent::PointerMove {
        position: draw::kurbo::Point::new(4.0, 4.0),
    });
    assert_eq!(scene.view.cursor_style(), None);
}

#[cfg(feature = "input")]
#[test]
fn canvas_input_and_ime_caret_forward_events_and_invalidate_reactive_drawing() {
    use crate::input::{Code, Key, Modifiers, NamedKey, SurfaceInputEvent, SurfaceInputHandling};

    let pressed_enter = binding(false);
    let caret_x = binding(12.0_f32);

    let mut scene = mount(
        Canvas::new({
            let pressed_enter = pressed_enter.clone();
            move |cx| {
                cx.scope(pressed_enter, |cx, active| {
                    let side = if *active { 24.0 } else { 8.0 };
                    cx.fill(Rect::from_size(Size::new(side, side)), WorkingColor::WHITE);
                });
            }
        })
        .on_input({
            let pressed_enter = pressed_enter.clone();
            let caret_x = caret_x.clone();
            move |event| {
                if let SurfaceInputEvent::Key {
                    pressed: true,
                    key: Key::Named(NamedKey::Enter),
                    ..
                } = event
                {
                    pressed_enter.set(true);
                    caret_x.set(28.0);
                }
            }
        })
        .on_ime_caret(move || {
            Some(Rect::new(
                Point::new(caret_x.snapshot(), 6.0),
                Size::new(2.0, 18.0),
            ))
        }),
    );

    assert!(scene.view.wants_input_events());
    assert_eq!(
        scene.view.ime_caret(),
        Some(draw::kurbo::Rect::new(12.0, 6.0, 14.0, 24.0))
    );

    let mut content = record(&mut scene);
    let _ = content.take_change();
    let invalidations = counting_invalidator(&scene);

    assert_eq!(
        scene.view.input(&SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Named(NamedKey::Enter),
            code: Code::Enter,
            modifiers: Modifiers::empty(),
            repeat: false,
        }),
        SurfaceInputHandling::Ignored
    );

    assert!(pressed_enter.snapshot());
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        1,
        "mutating a scoped signal inside on_input schedules a host pass"
    );
    let _ = update(&mut scene);
    assert!(matches!(
        content.take_change(),
        Some(ContentChange::Edit(_))
    ));
    assert_eq!(
        scene.view.ime_caret(),
        Some(draw::kurbo::Rect::new(28.0, 6.0, 30.0, 24.0))
    );
}

#[test]
fn canvas_without_accessibility_children_reports_none() {
    let scene = mount(Canvas::new(|cx| {
        cx.fill(Rect::from_size(Size::new(20.0, 20.0)), red());
    }));
    assert!(scene.view.accessibility_children().is_empty());
    assert_eq!(scene.view.accessibility_revision().snapshot(), 0);
}

#[derive(Clone, Debug, PartialEq)]
struct A11yBar {
    id: u64,
    name: &'static str,
    value: i32,
    selected: bool,
    x: f32,
}

fn bar(id: u64, name: &'static str, value: i32, selected: bool, x: f32) -> A11yBar {
    A11yBar {
        id,
        name,
        value,
        selected,
        x,
    }
}

fn mount_bar_a11y_canvas(
    bars: nami::Binding<Vec<A11yBar>>,
    offset: nami::Binding<Affine2>,
    show_extra: nami::Binding<bool>,
    activated: Rc<Cell<u64>>,
) -> MountedCanvas {
    use waterui_accessibility::{AccessibilityRole, AccessibilityState};
    use waterui_core::Str;
    use waterui_text::Text;

    mount(Canvas::new(move |cx| {
        cx.transform(offset, |cx| {
            cx.each(
                bars,
                |bar: &A11yBar| bar.id,
                move |cx, bar| {
                    let id = bar.snapshot().id;
                    let activated = Rc::clone(&activated);
                    cx.accessibility(
                        super::AccessibilityElement::new(
                            id,
                            bar.map(|b| Rect::new(Point::new(b.x, 0.0), Size::new(30.0, 50.0))),
                            AccessibilityRole::Button,
                        )
                        .label(bar.map(|b| Text::verbatim(b.name)))
                        .value(bar.map(|b| Str::from(format!("${}", b.value))))
                        .state(bar.map(|b| AccessibilityState::new().selected(b.selected)))
                        .on_activate(move || activated.set(id)),
                    );
                },
            );
        });
        cx.scope(show_extra, |cx, show: &bool| {
            if *show {
                cx.accessibility(
                    super::AccessibilityElement::new(
                        99,
                        Rect::new(Point::new(0.0, 60.0), Size::new(80.0, 16.0)),
                        AccessibilityRole::Text,
                    )
                    .label("Total")
                    .state(AccessibilityState::new().disabled(true)),
                );
            }
        });
    }))
}

#[test]
fn canvas_accessibility_children_follow_signals_transforms_and_collections() {
    use waterui_core::Str;

    let bars = binding(vec![
        bar(10, "Jan", 120, false, 0.0),
        bar(20, "Feb", 180, true, 40.0),
    ]);
    let offset = binding(Affine2::translate(10.0, 5.0));
    let show_extra = binding(false);
    let activated = Rc::new(Cell::new(0_u64));
    let mut scene = mount_bar_a11y_canvas(
        bars.clone(),
        offset.clone(),
        show_extra.clone(),
        Rc::clone(&activated),
    );
    let _content = record(&mut scene);

    let revision = scene.view.accessibility_revision();
    let rev0 = revision.snapshot();
    assert_initial_bar_children(&scene.view, &activated);

    // Live transform change updates transformed bounds and bumps revision.
    offset.set(Affine2::translate(20.0, 15.0));
    let rev1 = revision.snapshot();
    assert!(
        rev1 > rev0,
        "transform change must bump accessibility revision"
    );
    assert_eq!(
        scene.view.accessibility_children()[0].bounds(),
        Rect::new(Point::new(20.0, 15.0), Size::new(30.0, 50.0))
    );

    // Reorder + value update in `cx.each` applies on prepare.
    bars.set(vec![
        bar(20, "Feb", 200, false, 0.0),
        bar(10, "Jan", 120, true, 40.0),
    ]);
    let _ = update(&mut scene);
    let rev2 = revision.snapshot();
    assert!(rev2 > rev1, "collection reorder/update must bump revision");
    let children = scene.view.accessibility_children();
    assert_eq!(children[0].id(), 20);
    assert_eq!(children[0].value().map(Str::as_str), Some("$200"));
    assert_eq!(children[1].id(), 10);
    assert!(children[1].state().is_selected());

    // `cx.scope` adds a disabled element whose `activate` returns false.
    show_extra.set(true);
    let _ = update(&mut scene);
    let rev3 = revision.snapshot();
    assert!(rev3 > rev2, "scope update must bump revision");
    let children = scene.view.accessibility_children();
    assert_eq!(children.len(), 3);
    assert_eq!(children[2].id(), 99);
    assert_eq!(children[2].label().map(Str::as_str), Some("Total"));
    assert!(children[2].state().is_disabled());
    assert!(!children[2].activate());
}

fn assert_initial_bar_children(view: &super::CanvasView, activated: &Cell<u64>) {
    use waterui_accessibility::AccessibilityRole;
    use waterui_core::Str;

    let children = view.accessibility_children();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].id(), 10);
    assert_eq!(
        children[0].bounds(),
        Rect::new(Point::new(10.0, 5.0), Size::new(30.0, 50.0))
    );
    assert_eq!(children[0].role(), &AccessibilityRole::Button);
    assert_eq!(children[0].label().map(Str::as_str), Some("Jan"));
    assert_eq!(children[0].value().map(Str::as_str), Some("$120"));
    assert!(!children[0].state().is_selected());
    assert!(children[0].activate());
    assert_eq!(activated.get(), 10);

    assert_eq!(children[1].id(), 20);
    assert_eq!(
        children[1].bounds(),
        Rect::new(Point::new(50.0, 5.0), Size::new(30.0, 50.0))
    );
    assert!(children[1].state().is_selected());
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "share id")]
fn canvas_accessibility_duplicate_ids_report_contract_violation() {
    use waterui_accessibility::AccessibilityRole;

    let scene = mount(Canvas::new(|cx| {
        cx.accessibility(super::AccessibilityElement::new(
            7,
            Rect::from_size(Size::new(10.0, 10.0)),
            AccessibilityRole::Button,
        ));
        cx.accessibility(super::AccessibilityElement::new(
            7,
            Rect::from_size(Size::new(20.0, 20.0)),
            AccessibilityRole::Button,
        ));
    }));
    let _ = scene.view.accessibility_children();
}

#[test]
fn canvas_redraw_handle_wakes_across_threads_and_stops_after_unmount() {
    let captured = Rc::new(core::cell::RefCell::new(None));
    let slot = Rc::clone(&captured);
    let scene = mount(Canvas::new(move |cx| {
        *slot.borrow_mut() = Some(cx.redraw_handle());
    }));
    let redraw = captured
        .borrow_mut()
        .take()
        .expect("Cx::redraw_handle captured during mount");

    // Captured before invalidator install; calling before install is a no-op.
    redraw.request_redraw();

    let count = counting_invalidator(&scene);
    let worker_handle = redraw.clone();
    std::thread::spawn(move || {
        worker_handle.request_redraw();
    })
    .join()
    .expect("worker thread completes");
    assert_eq!(
        count.load(Ordering::Relaxed),
        1,
        "background thread RedrawHandle request must wake mounted host"
    );

    scene.view.set_invalidator(None);
    redraw.request_redraw();
    assert_eq!(
        count.load(Ordering::Relaxed),
        1,
        "RedrawHandle request after unmount must redraw nothing"
    );
}

#[test]
fn canvas_accessibility_interpolated_text_strips_bidi_isolates() {
    use waterui_accessibility::AccessibilityRole;
    use waterui_core::Str;
    use waterui_text::{StyledStr, Text};

    let scene = mount(Canvas::new(move |cx| {
        cx.accessibility(
            super::AccessibilityElement::new(
                1,
                Rect::from_size(Size::new(30.0, 50.0)),
                AccessibilityRole::Button,
            )
            .label(Text::verbatim("\u{2068}Jan\u{2069}"))
            .value(Text::verbatim("$\u{2068}120\u{2069}")),
        );
        cx.accessibility(
            super::AccessibilityElement::new(
                2,
                Rect::from_size(Size::new(30.0, 50.0)),
                AccessibilityRole::Text,
            )
            .label(StyledStr::plain("\u{2068}Feb\u{2069}")),
        );
    }));

    let children = scene.view.accessibility_children();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].label().map(Str::as_str), Some("Jan"));
    assert_eq!(children[0].value().map(Str::as_str), Some("$120"));
    assert_eq!(children[1].label().map(Str::as_str), Some("Feb"));
}

#[test]
fn every_requests_next_deadline_steps_at_boundaries_and_catches_up() {
    use core::time::Duration;

    let interval = Duration::from_millis(500);
    let mut scene = mount(Canvas::new(move |cx| {
        let tick = cx.every(interval);
        cx.transform(
            tick.map(|t| Affine2::translate(t.as_secs_f32() * 1000.0, 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let start = crate::draw::Instant::now();
    let mut first_next = NextFrame::Idle;
    let mut content = Content::record(&LayoutSize::new(), |recorder| {
        first_next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, start),
        );
    });
    assert_eq!(first_next, NextFrame::At(start + interval));
    assert!(!first_next.wants_frame());
    let _ = content.take_change();

    // Before the deadline: no operand update, same deadline stays armed.
    assert_eq!(
        update_at(&mut scene, start + Duration::from_millis(200)),
        SceneUpdate::Retained {
            next: NextFrame::At(start + interval),
        }
    );
    assert_eq!(
        content.take_change(),
        None,
        "a frame before the periodic deadline must not advance the signal"
    );

    // At the deadline: steps to 500 ms and schedules start + 1000 ms.
    assert_eq!(
        update_at(&mut scene, start + interval),
        SceneUpdate::Retained {
            next: NextFrame::At(start + interval * 2),
        }
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("reaching the deadline updates the bound operand in place");
    };
    let Operand::Transform(moved) = updates[0].value else {
        panic!("expected transform operand update");
    };
    assert!(
        (moved.translation().x - 500.0).abs() < 1e-3,
        "step 1 must read 500 ms, got {}",
        moved.translation().x
    );

    // Late frame (skipping 1000 ms and 1500 ms): catches up to 1500 ms and
    // schedules 2000 ms without looping or drifting.
    assert_eq!(
        update_at(&mut scene, start + Duration::from_millis(1750)),
        SceneUpdate::Retained {
            next: NextFrame::At(start + interval * 4),
        }
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("a late frame advances to the latest completed step");
    };
    let Operand::Transform(moved) = updates[0].value else {
        panic!("expected transform operand update");
    };
    assert!(
        (moved.translation().x - 1500.0).abs() < 1e-3,
        "late frame at 1750 ms must catch up to 1500 ms, got {}",
        moved.translation().x
    );
}

#[test]
fn every_inside_scope_anchors_to_first_frame_and_idles_when_removed() {
    use core::time::Duration;

    let focused = binding(false);
    let seen = Rc::new(Cell::new(Duration::ZERO));
    let mut scene = mount(Canvas::new({
        let focused = focused.clone();
        let seen = Rc::clone(&seen);
        move |cx| {
            let seen = Rc::clone(&seen);
            cx.scope(focused, move |cx, active: &bool| {
                if *active {
                    let blink = cx.every(Duration::from_millis(500));
                    let seen = Rc::clone(&seen);
                    cx.keep(blink.watch(move |change| seen.set(*change.value())));
                    cx.transform(
                        blink.map(|t| Affine2::translate(t.as_secs_f32() * 1000.0, 0.0)),
                        |cx| cx.fill(Rect::from_size(Size::new(2.0, 16.0)), red()),
                    );
                }
            });
        }
    }));

    let t0 = crate::draw::Instant::now();
    let mut first_next = NextFrame::Perpetual;
    let _content = Content::record(&LayoutSize::new(), |recorder| {
        first_next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, t0),
        );
    });
    assert_eq!(first_next, NextFrame::Idle);

    // Focusing later creates the clock inside the scope; its first presented
    // frame at t1 anchors it cleanly at 0 ms, scheduling t1 + 500 ms.
    focused.set(true);
    let t1 = t0 + Duration::from_millis(1234);
    assert_eq!(
        update_at(&mut scene, t1),
        SceneUpdate::Retained {
            next: NextFrame::At(t1 + Duration::from_millis(500)),
        }
    );
    assert_eq!(seen.get(), Duration::ZERO);

    assert_eq!(
        update_at(&mut scene, t1 + Duration::from_millis(500)),
        SceneUpdate::Retained {
            next: NextFrame::At(t1 + Duration::from_millis(1000)),
        }
    );
    assert_eq!(seen.get(), Duration::from_millis(500));

    // Unfocusing drops the scope's recording and its periodic clock: back to Idle.
    focused.set(false);
    assert_eq!(
        update_at(&mut scene, t1 + Duration::from_millis(600)),
        SceneUpdate::Retained {
            next: NextFrame::Idle,
        }
    );
}

#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "interval must be non-zero"))]
fn every_zero_interval_reports_contract_violation() {
    let mut scene = mount(Canvas::new(|cx| {
        let tick = cx.every(core::time::Duration::ZERO);
        cx.transform(
            tick.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let start = crate::draw::Instant::now();
    let mut next = NextFrame::Idle;
    let _content = Content::record(&LayoutSize::new(), |recorder| {
        next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, start),
        );
    });
    assert_eq!(next, NextFrame::Perpetual);
}

#[test]
fn after_requests_deadline_once_then_idles() {
    use core::time::Duration;

    let delay = Duration::from_millis(300);
    let mut scene = mount(Canvas::new(move |cx| {
        let ready = cx.after(delay);
        cx.transform(
            ready.map(|done| Affine2::translate(if done { 10.0 } else { 0.0 }, 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let start = crate::draw::Instant::now();
    let mut first_next = NextFrame::Idle;
    let mut content = Content::record(&LayoutSize::new(), |recorder| {
        first_next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, start),
        );
    });
    assert_eq!(first_next, NextFrame::At(start + delay));
    let _ = content.take_change();

    assert_eq!(
        update_at(&mut scene, start + Duration::from_millis(150)),
        SceneUpdate::Retained {
            next: NextFrame::At(start + delay),
        }
    );
    assert_eq!(content.take_change(), None);

    assert_eq!(
        update_at(&mut scene, start + delay),
        SceneUpdate::Retained {
            next: NextFrame::Idle,
        }
    );
    let Some(ContentChange::Update(updates)) = content.take_change() else {
        panic!("firing `after` updates its bound operand");
    };
    let Operand::Transform(moved) = updates[0].value else {
        panic!("expected transform operand update");
    };
    assert!((moved.translation().x - 10.0).abs() < 1e-3);

    // Once fired, it stays true and keeps returning Idle.
    assert_eq!(
        update_at(&mut scene, start + Duration::from_secs(1)),
        SceneUpdate::Retained {
            next: NextFrame::Idle,
        }
    );
    assert_eq!(content.take_change(), None);
}

#[test]
fn after_zero_delay_flips_immediately_and_idles() {
    let seen = Rc::new(Cell::new(false));
    let mut scene = mount(Canvas::new({
        let seen = Rc::clone(&seen);
        move |cx| {
            let ready = cx.after(core::time::Duration::ZERO);
            let seen_watch = Rc::clone(&seen);
            cx.keep(ready.watch(move |change| seen_watch.set(*change.value())));
            cx.transform(
                ready.map(|done| Affine2::translate(if done { 1.0 } else { 0.0 }, 0.0)),
                |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
            );
        }
    }));
    let start = crate::draw::Instant::now();
    let mut next = NextFrame::Perpetual;
    let _content = Content::record(&LayoutSize::new(), |recorder| {
        next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, start),
        );
    });
    assert!(seen.get());
    assert_eq!(next, NextFrame::Idle);
}

#[test]
fn clocks_merge_earliest_deadline_and_respect_continuous_precedence() {
    use core::time::Duration;

    // Two periodic clocks (200 ms, 500 ms) + one-shot (350 ms) + bounded (100 ms).
    let mut scene = mount(Canvas::new(|cx| {
        let fast = cx.every(Duration::from_millis(200));
        let slow = cx.every(Duration::from_millis(500));
        let once = cx.after(Duration::from_millis(350));
        let intro = cx.time_until(Duration::from_millis(100));
        cx.transform(
            fast.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
        cx.transform(
            slow.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
        cx.transform(
            once.map(|done| Affine2::translate(if done { 1.0 } else { 0.0 }, 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
        cx.transform(
            intro.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let t0 = crate::draw::Instant::now();
    let mut first_next = NextFrame::Idle;
    let _content = Content::record(&LayoutSize::new(), |recorder| {
        first_next = scene.view.record(
            &mut scene.session,
            recorder,
            &scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, t0),
        );
    });
    assert_eq!(
        first_next,
        NextFrame::Finite,
        "Finite time_until must beat At deadlines while running"
    );

    // Once `time_until(100 ms)` finishes, the earliest `At` (200 ms) takes over.
    assert_eq!(
        update_at(&mut scene, t0 + Duration::from_millis(100)),
        SceneUpdate::Retained {
            next: NextFrame::At(t0 + Duration::from_millis(200)),
        }
    );
    // At 200 ms, fast advances to next=400 ms, so once(350 ms) is now earliest.
    assert_eq!(
        update_at(&mut scene, t0 + Duration::from_millis(200)),
        SceneUpdate::Retained {
            next: NextFrame::At(t0 + Duration::from_millis(350)),
        }
    );
    // At 350 ms, once fires and retires, so fast(400 ms) beats slow(500 ms).
    assert_eq!(
        update_at(&mut scene, t0 + Duration::from_millis(350)),
        SceneUpdate::Retained {
            next: NextFrame::At(t0 + Duration::from_millis(400)),
        }
    );
    // At 400 ms, fast moves to 600 ms, so slow(500 ms) is now earliest.
    assert_eq!(
        update_at(&mut scene, t0 + Duration::from_millis(400)),
        SceneUpdate::Retained {
            next: NextFrame::At(t0 + Duration::from_millis(500)),
        }
    );

    // Perpetual beats everything.
    let mut perpetual_scene = mount(Canvas::new(|cx| {
        let t = cx.time();
        let tick = cx.every(Duration::from_millis(500));
        cx.transform(t.map(|d| Affine2::translate(d.as_secs_f32(), 0.0)), |cx| {
            cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red());
        });
        cx.transform(
            tick.map(|d| Affine2::translate(d.as_secs_f32(), 0.0)),
            |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
        );
    }));
    let mut perp_next = NextFrame::Idle;
    let _content = Content::record(&LayoutSize::new(), |recorder| {
        perp_next = perpetual_scene.view.record(
            &mut perpetual_scene.session,
            recorder,
            &perpetual_scene.resources,
            SceneFrame::new(100.0, 50.0, 1.0, t0),
        );
    });
    assert_eq!(perp_next, NextFrame::Perpetual);
}

#[test]
fn after_firing_scope_that_creates_every_clock_arms_deadline_without_borrow_conflict() {
    use core::time::Duration;

    let mut scene = mount(Canvas::new(|cx| {
        let ready = cx.after(Duration::from_millis(100));
        cx.scope(ready, |cx, done: &bool| {
            if *done {
                let blink = cx.every(Duration::from_millis(500));
                cx.transform(
                    blink.map(|t| Affine2::translate(t.as_secs_f32(), 0.0)),
                    |cx| cx.fill(Rect::from_size(Size::new(1.0, 1.0)), red()),
                );
            }
        });
    }));
    let t0 = crate::draw::Instant::now();
    let _content = record_sized(&mut scene, 100.0, 50.0, t0);

    // At t0 + 100 ms, `after` fires synchronously inside `advance_clocks`,
    // re-recording the scope and registering `cx.every(500 ms)` anchored at t1.
    let t1 = t0 + Duration::from_millis(100);
    assert_eq!(
        update_at(&mut scene, t1),
        SceneUpdate::Retained {
            next: NextFrame::At(t1 + Duration::from_millis(500)),
        }
    );
}
