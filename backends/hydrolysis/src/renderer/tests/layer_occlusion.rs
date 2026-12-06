//! A layer mounted over its siblings — a `when` payload, an overlay sibling
//! in a `zstack` — paints above the content beneath it but registers no
//! hit-test occluder the way an anchored overlay or a context menu does.
//! Hit-testing must still stop at the topmost target the press lands on,
//! whichever engine (pointer targets or gesture recognizers) carries it —
//! and whatever kind of layer mounted it.
//!
//! Reproduced from the watergram media viewer: a full-window viewer shown
//! with `when(viewer_open, ...)` over a message list, where one click on the
//! viewer's next-arrow dispatched both the arrow's handler and the tap
//! handler of the list row underneath.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use accesskit::Role;
use nami::Binding;
use nami::collection::SignalCollection;
use waterui::component::list::List;
use waterui::component::text;
use waterui::widget::condition::when;
use waterui::{AnyView, ViewExt as _};
use waterui_controls::button::button;
use waterui_controls::text_field::field;
use waterui_core::Str;
use waterui_core::handler::AnyViewBuilder;
use waterui_core::id::SelfId;
use waterui_graphics::canvas::Canvas;
use waterui_graphics::input::SurfaceInputEvent;
use waterui_layout::scroll::scroll;
use waterui_layout::stack::{vstack, zstack};

use super::popup_windows::find_by_label;
use super::{MinimalTestTheme, test_environment};
use crate::HeadlessRuntime;
use crate::platform::{InputEvent, PointerButton, PointerKind};

const WINDOW: (u32, u32) = (400, 700);
const ROWS: usize = 4;
const ROW_H: f32 = 48.0;
/// The tail row's tap region covers the middle of the window, where the
/// overlay centers its contents.
const TAP_ROW_H: f32 = 500.0;

fn primary_click(runtime: &mut HeadlessRuntime, x: f32, y: f32) {
    for event in [
        InputEvent::PointerDown {
            id: 1,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        },
        InputEvent::PointerUp {
            id: 1,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        },
    ] {
        runtime.push_input_event(event);
    }
}

fn pump_until_settled(runtime: &mut HeadlessRuntime) -> Option<accesskit::TreeUpdate> {
    for _ in 0..64 {
        let _ = runtime.pump_at(false, Instant::now());
        if runtime.is_settled() {
            break;
        }
    }
    runtime.accessibility_tree()
}

/// The a11y bounds `label`'s control was last seen with.
fn bounds_of(runtime: &mut HeadlessRuntime, role: Role, label: &str) -> accesskit::Rect {
    pump_until_settled(runtime)
        .as_ref()
        .and_then(|update| find_by_label(update, role, label))
        .and_then(|(_, node)| node.bounds())
        .unwrap_or_else(|| panic!("{label} must emit a node with bounds"))
}

/// A `scroll`ed `List` whose last row is `tail` — the row the layer covers.
fn list_with_tail(tail: impl Fn() -> AnyView + 'static) -> AnyView {
    let tail = Rc::new(tail);
    AnyView::new(scroll(List::for_each(
        SignalCollection::new((0..ROWS).map(SelfId::new).collect::<Vec<_>>()),
        move |row| {
            let index = row.into_inner();
            if index == ROWS - 1 {
                tail()
            } else {
                AnyView::new(vstack((text(format!("Row {index}")),)).size(f32::INFINITY, ROW_H))
            }
        },
    )))
}

/// The tail row carries the `.on_tap` region the layer must occlude.
fn tap_tail_row(taps: Rc<RefCell<u32>>) -> AnyView {
    AnyView::new(
        vstack((text("Tail row"),))
            .size(f32::INFINITY, TAP_ROW_H)
            .on_tap(move || *taps.borrow_mut() += 1),
    )
}

/// The tail row carries a `button` — a pointer target the layer's gesture
/// must occlude.
fn button_tail_row(pressed: Rc<Cell<bool>>) -> AnyView {
    AnyView::new(
        vstack((button("Row button").action(move || pressed.set(true)),))
            .size(f32::INFINITY, TAP_ROW_H),
    )
}

fn runtime(builder: AnyViewBuilder<AnyView>) -> HeadlessRuntime {
    HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        WINDOW.0,
        WINDOW.1,
        MinimalTestTheme::default(),
    )
}

/// The watergram repro: a `when`-mounted viewer's control is a pointer
/// target; the row underneath is a tap gesture. One press on the arrow must
/// dispatch exactly one handler — the pointer dispatch and the gesture
/// engine see one hit-test order, not two.
#[test]
fn when_layer_control_press_does_not_fall_through_to_the_row_tap() {
    let open = Binding::container(false);
    let next = Rc::new(Cell::new(false));
    let taps = Rc::new(RefCell::new(0_u32));
    let view_open = open.clone();
    let view_next = next.clone();
    let view_taps = taps.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let open = view_open.clone();
        let next = view_next.clone();
        let taps = view_taps.clone();
        AnyView::new(zstack((
            list_with_tail(move || tap_tail_row(taps.clone())),
            when(open, move || {
                let next = next.clone();
                vstack((button("Next").action(move || next.set(true)),))
                    .size(f32::INFINITY, f32::INFINITY)
            }),
        )))
    }));
    assert!(pump_until_settled(&mut runtime).is_some());
    open.set(true);
    pump_until_settled(&mut runtime);

    let next_bounds = bounds_of(&mut runtime, Role::Button, "Next");
    let (x, y) = (
        crate::num_cast::f64_as_f32(f64::midpoint(next_bounds.x0, next_bounds.x1)),
        crate::num_cast::f64_as_f32(f64::midpoint(next_bounds.y0, next_bounds.y1)),
    );
    assert!(
        y > crate::num_cast::usize_as_f32(ROWS).mul_add(ROW_H, -ROW_H),
        "the layer's control must sit over the tail row's tap region"
    );

    primary_click(&mut runtime, x, y);
    pump_until_settled(&mut runtime);

    assert!(next.get(), "the layer's control must run its action");
    assert_eq!(
        *taps.borrow(),
        0,
        "the press must not reach the tap region underneath the layer"
    );
}

/// The mirror: the `when`-mounted layer is a tap gesture region; the row
/// underneath carries a pointer-target control. The layer's gesture still
/// outranks the row's control — topmost hittable wins in both directions.
#[test]
fn when_layer_tap_press_does_not_fall_through_to_the_row_button() {
    let open = Binding::container(false);
    let layer_taps = Rc::new(RefCell::new(0_u32));
    let row_presses = Rc::new(Cell::new(false));
    let view_open = open.clone();
    let view_layer_taps = layer_taps.clone();
    let view_row_presses = row_presses.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let open = view_open.clone();
        let layer_taps = view_layer_taps.clone();
        let row_presses = view_row_presses.clone();
        AnyView::new(zstack((
            list_with_tail(move || button_tail_row(row_presses.clone())),
            when(open, move || {
                let layer_taps = layer_taps.clone();
                vstack((text("Viewer"),))
                    .size(f32::INFINITY, f32::INFINITY)
                    .on_tap(move || *layer_taps.borrow_mut() += 1)
            }),
        )))
    }));
    assert!(pump_until_settled(&mut runtime).is_some());
    open.set(true);
    pump_until_settled(&mut runtime);

    let button_bounds = bounds_of(&mut runtime, Role::Button, "Row button");
    let (x, y) = (
        crate::num_cast::f64_as_f32(f64::midpoint(button_bounds.x0, button_bounds.x1)),
        crate::num_cast::f64_as_f32(f64::midpoint(button_bounds.y0, button_bounds.y1)),
    );

    primary_click(&mut runtime, x, y);
    pump_until_settled(&mut runtime);

    assert_eq!(
        *layer_taps.borrow(),
        1,
        "the layer's tap region must take the press"
    );
    assert!(
        !row_presses.get(),
        "the press must not reach the control underneath the layer"
    );
}

/// The same rule when both sides are gestures: a tap on the layer's own
/// `.on_tap` region, off any control, still reaches exactly one handler.
#[test]
fn when_layer_tap_press_does_not_fall_through_to_the_row_tap() {
    let open = Binding::container(false);
    let layer_taps = Rc::new(RefCell::new(0_u32));
    let row_taps = Rc::new(RefCell::new(0_u32));
    let view_open = open.clone();
    let view_layer_taps = layer_taps.clone();
    let view_row_taps = row_taps.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let open = view_open.clone();
        let layer_taps = view_layer_taps.clone();
        let row_taps = view_row_taps.clone();
        AnyView::new(zstack((
            list_with_tail(move || tap_tail_row(row_taps.clone())),
            when(open, move || {
                let layer_taps = layer_taps.clone();
                vstack((text("Viewer"),))
                    .size(f32::INFINITY, f32::INFINITY)
                    .on_tap(move || *layer_taps.borrow_mut() += 1)
            }),
        )))
    }));
    assert!(pump_until_settled(&mut runtime).is_some());
    open.set(true);
    pump_until_settled(&mut runtime);

    // A point on the viewer with no control of its own: the tail row's tap
    // region underneath must still not take it.
    let (x, y) = (
        crate::num_cast::u32_as_f32(WINDOW.0) / 2.0,
        crate::num_cast::u32_as_f32(WINDOW.1) / 2.0,
    );
    primary_click(&mut runtime, x, y);
    pump_until_settled(&mut runtime);

    assert_eq!(
        *layer_taps.borrow(),
        1,
        "the layer's tap region must take the press"
    );
    assert_eq!(
        *row_taps.borrow(),
        0,
        "the press must not reach the tap region underneath the layer"
    );
}

/// A static `zstack` overlay sibling — the same layering without the `when`
/// mount — obeys the same topmost-hittable rule.
#[test]
fn zstack_overlay_sibling_press_does_not_fall_through_to_the_row_tap() {
    let next = Rc::new(Cell::new(false));
    let taps = Rc::new(RefCell::new(0_u32));
    let view_next = next.clone();
    let view_taps = taps.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let next = view_next.clone();
        let taps = view_taps.clone();
        AnyView::new(zstack((
            list_with_tail(move || tap_tail_row(taps.clone())),
            vstack((button("Next").action(move || next.set(true)),))
                .size(f32::INFINITY, f32::INFINITY),
        )))
    }));
    pump_until_settled(&mut runtime);

    let next_bounds = bounds_of(&mut runtime, Role::Button, "Next");
    let (x, y) = (
        crate::num_cast::f64_as_f32(f64::midpoint(next_bounds.x0, next_bounds.x1)),
        crate::num_cast::f64_as_f32(f64::midpoint(next_bounds.y0, next_bounds.y1)),
    );
    primary_click(&mut runtime, x, y);
    pump_until_settled(&mut runtime);

    assert!(next.get(), "the overlay's control must run its action");
    assert_eq!(
        *taps.borrow(),
        0,
        "the press must not reach the tap region underneath the overlay"
    );
}

/// An overlay sized to `+inf` on one or both axes fills its parent `zstack`
/// without imposing a window minimum on the unbounded axis, while preserving
/// finite minima on any bounded axis.
#[test]
fn unbounded_overlay_clears_only_the_unbounded_window_minimum_axes() {
    let open = Binding::bool(false);
    let view_open = open.clone();
    let env = test_environment();
    let mut runtime = HeadlessRuntime::new_for_tests(
        env.clone(),
        AnyViewBuilder::<AnyView>::new(move || {
            let open = view_open.clone();
            AnyView::new(zstack((
                vstack((text("Panel"),)).size(200.0, 120.0),
                vstack((text("Banner"),)).size(f32::INFINITY, 40.0),
                when(open, || {
                    vstack((text("Viewer"),)).size(f32::INFINITY, f32::INFINITY)
                }),
            )))
        }),
        WINDOW.0,
        WINDOW.1,
        MinimalTestTheme::default(),
    );
    assert!(pump_until_settled(&mut runtime).is_some());
    let partial_min = runtime
        .renderer_mut()
        .measure_content_minimum(&env)
        .expect("the window tree is mounted");
    assert!(
        partial_min.width.abs() < f32::EPSILON,
        "unbounded width must leave no window minimum width, got {partial_min:?}"
    );
    assert!(
        (partial_min.height - 120.0).abs() < f32::EPSILON,
        "bounded height minimum must be preserved, got {partial_min:?}"
    );

    open.set(true);
    assert!(pump_until_settled(&mut runtime).is_some());
    let full_min = runtime
        .renderer_mut()
        .measure_content_minimum(&env)
        .expect("the window tree is mounted");
    assert_eq!(full_min, waterui_core::layout::Size::zero());
}

/// Clicking a `TextField` nested inside a container carrying `.on_tap` must
/// focus the field without also firing the container's tap on release, while
/// clicking the container's own padding outside the field still fires `.on_tap`.
#[test]
fn text_field_inside_on_tap_container_occludes_container_tap() {
    let query = Binding::container(Str::new());
    let container_taps = Rc::new(Cell::new(0u32));
    let view_query = query;
    let view_taps = container_taps.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let query = view_query.clone();
        let taps = view_taps.clone();
        AnyView::new(
            vstack((
                field("Query", &query).width(300.0).height(44.0),
                vstack((text("Chrome area"),)).size(300.0, 80.0),
            ))
            .size(340.0, 200.0)
            .on_tap(move || taps.set(taps.get() + 1)),
        )
    }));
    pump_until_settled(&mut runtime);

    let field_bounds = runtime.renderer().text_editing.text_input_targets[0].bounds;
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(field_bounds.center().x),
        crate::num_cast::f64_as_f32(field_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert!(
        runtime.focused_text_input_state().is_some(),
        "clicking the field must focus it"
    );
    assert_eq!(
        container_taps.get(),
        0,
        "clicking a child TextField must not fire the enclosing .on_tap"
    );

    // Clicking below the field, inside the container's own body, still fires `.on_tap`.
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(field_bounds.center().x),
        crate::num_cast::f64_as_f32(field_bounds.y1 + 40.0),
    );
    pump_until_settled(&mut runtime);
    assert_eq!(
        container_taps.get(),
        1,
        "clicking the container outside its TextField must still fire .on_tap"
    );
}

/// An overlay `TextField` or `Canvas` mounted above a `.on_tap` row in a
/// `zstack` stops the press from reaching the tap handler beneath it.
#[test]
fn zstack_overlay_text_field_and_canvas_occlude_underlying_tap() {
    let query = Binding::container(Str::new());
    let row_taps = Rc::new(RefCell::new(0_u32));
    let canvas_presses = Rc::new(Cell::new(0u32));
    let view_query = query;
    let view_taps = row_taps.clone();
    let view_canvas_presses = canvas_presses.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let query = view_query.clone();
        let taps = view_taps.clone();
        let canvas_presses = view_canvas_presses.clone();
        AnyView::new(zstack((
            list_with_tail(move || tap_tail_row(taps.clone())),
            vstack((
                field("Overlay field", &query).width(260.0).height(44.0),
                Canvas::new(|_cx| {})
                    .on_input(move |event| {
                        if matches!(
                            event,
                            SurfaceInputEvent::PointerButton { pressed: true, .. }
                        ) {
                            canvas_presses.set(canvas_presses.get() + 1);
                        }
                    })
                    .size(260.0, 80.0),
            ))
            .size(f32::INFINITY, f32::INFINITY),
        )))
    }));
    pump_until_settled(&mut runtime);

    let field_bounds = runtime.renderer().text_editing.text_input_targets[0].bounds;
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(field_bounds.center().x),
        crate::num_cast::f64_as_f32(field_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert!(runtime.focused_text_input_state().is_some());
    assert_eq!(
        *row_taps.borrow(),
        0,
        "an overlying TextField must occlude an underlying .on_tap row"
    );

    let embedded_target = &runtime.renderer().hit_test.embedded_input_targets[0];
    let canvas_bounds = embedded_target.to_window_rect(embedded_target.local_bounds);
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(canvas_bounds.center().x),
        crate::num_cast::f64_as_f32(canvas_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert_eq!(canvas_presses.get(), 1);
    assert_eq!(
        *row_taps.borrow(),
        0,
        "an overlying embedded input surface must occlude an underlying .on_tap row"
    );
}

/// A `.on_tap` scrim mounted above a `TextField` or embedded input surface in
/// a `zstack` owns presses landing on it: the scrim fires, focus leaves the
/// covered control, and the surface underneath receives no pointer press.
#[test]
fn when_layer_tap_scrim_occludes_underlying_text_field_and_canvas() {
    let open = Binding::bool(false);
    let query = Binding::container(Str::new());
    let scrim_taps = Rc::new(Cell::new(0u32));
    let canvas_presses = Rc::new(Cell::new(0u32));
    let view_open = open.clone();
    let view_query = query;
    let view_scrim_taps = scrim_taps.clone();
    let view_canvas_presses = canvas_presses.clone();
    let mut runtime = runtime(AnyViewBuilder::<AnyView>::new(move || {
        let open = view_open.clone();
        let query = view_query.clone();
        let scrim_taps = view_scrim_taps.clone();
        let canvas_presses = view_canvas_presses.clone();
        AnyView::new(zstack((
            vstack((
                field("Base field", &query).width(300.0).height(44.0),
                Canvas::new(|_cx| {})
                    .on_input(move |event| {
                        if matches!(
                            event,
                            SurfaceInputEvent::PointerButton { pressed: true, .. }
                        ) {
                            canvas_presses.set(canvas_presses.get() + 1);
                        }
                    })
                    .size(300.0, 120.0),
            ))
            .size(f32::INFINITY, f32::INFINITY),
            when(open, move || {
                let scrim_taps = scrim_taps.clone();
                vstack((text("Scrim"),))
                    .size(f32::INFINITY, f32::INFINITY)
                    .on_tap(move || scrim_taps.set(scrim_taps.get() + 1))
            }),
        )))
    }));
    pump_until_settled(&mut runtime);

    let field_bounds = runtime.renderer().text_editing.text_input_targets[0].bounds;
    let embedded_target = &runtime.renderer().hit_test.embedded_input_targets[0];
    let canvas_bounds = embedded_target.to_window_rect(embedded_target.local_bounds);

    // Focus the underlying field first, then mount the scrim over both.
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(field_bounds.center().x),
        crate::num_cast::f64_as_f32(field_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert!(runtime.focused_text_input_state().is_some());

    open.set(true);
    pump_until_settled(&mut runtime);

    // Clicking the scrim over the underlying TextField fires the scrim and drops field focus.
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(field_bounds.center().x),
        crate::num_cast::f64_as_f32(field_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert_eq!(scrim_taps.get(), 1);
    assert!(
        runtime.focused_text_input_state().is_none(),
        "clicking an overlying scrim must not keep focus on the occluded TextField"
    );

    // Clicking the scrim over the underlying Canvas fires the scrim without pressing the Canvas.
    primary_click(
        &mut runtime,
        crate::num_cast::f64_as_f32(canvas_bounds.center().x),
        crate::num_cast::f64_as_f32(canvas_bounds.center().y),
    );
    pump_until_settled(&mut runtime);
    assert_eq!(scrim_taps.get(), 2);
    assert_eq!(
        canvas_presses.get(),
        0,
        "clicking an overlying scrim must not deliver PointerButton to the occluded Canvas"
    );
}
