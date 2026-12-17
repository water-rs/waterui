//! Coverage for water-rs/waterui#4322: query- and element-level scroll
//! terminals (`scroll_up`, `scroll_down`, `scroll_left`, `scroll_right`,
//! `scroll_by`, and `scroll_into_view`) without touching `accesskit`.

use waterui::ViewExt as _;
use waterui::component::list::List;
use waterui::component::{hstack, spacer, text};
use waterui::id::SelfId;
use waterui::layout::scroll::ScrollView;
use waterui::reactive::collection::BindingList;
use waterui_testing::{Axis, Role, ui};

const ROW_COUNT: i32 = 100;

fn row_items() -> BindingList<SelfId<i32>> {
    BindingList::from((1..=ROW_COUNT).map(SelfId::new).collect::<Vec<_>>())
}

fn row_label(row: i32) -> String {
    format!("Row {row}")
}

#[test]
fn semantic_list_scroll_down_up_and_into_view() {
    let mut app =
        ui().mount(|| List::for_each(row_items(), |item| text(row_label(item.into_inner()))));

    let initial_y = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("list exposes scroll_y");
    assert!((initial_y - 0.0).abs() < f64::EPSILON);

    app.query().role(Role::LIST).scroll_down();
    let after_down = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("list exposes scroll_y");
    assert!(
        after_down > initial_y,
        "scroll_down must advance scroll_y: initial={initial_y}, after_down={after_down}"
    );

    app.query().role(Role::LIST).scroll_up();
    let after_up = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("list exposes scroll_y");
    assert!(
        (after_up - 0.0).abs() < 1e-3,
        "scroll_up must return scroll_y to top: after_up={after_up}"
    );

    app.query()
        .role(Role::LIST_ITEM)
        .label("Row 80")
        .scroll_into_view();
    let after_into_view = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("list exposes scroll_y");
    assert!(
        after_into_view >= 79.0,
        "scroll_into_view on Row 80 must move semantic row offset: {after_into_view}"
    );

    // ElementRef handles expose the same scroll terminals.
    let row_1 = app.query().role(Role::LIST_ITEM).label("Row 1").single();
    row_1.scroll_into_view(&mut app);
    let back_to_top = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("list exposes scroll_y");
    assert!(
        (back_to_top - 0.0).abs() < 1e-3,
        "ElementRef::scroll_into_view on Row 1 must return scroll_y to top: {back_to_top}"
    );
}

#[test]
fn semantic_horizontal_scroll_right_and_left() {
    let mut app = ui().mount(|| {
        ScrollView::new(
            Axis::Horizontal,
            hstack((
                text("Start").size(200.0, 40.0),
                text("End").size(200.0, 40.0),
            )),
        )
    });

    app.query().role(Role::SCROLL_VIEW).scroll_right();
    let after_right = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_x()
        .expect("horizontal scroll view exposes scroll_x");
    assert!(
        after_right > 0.0,
        "scroll_right must advance scroll_x: {after_right}"
    );

    let scroller = app.query().role(Role::SCROLL_VIEW).single();
    scroller.scroll_left(&mut app);
    let after_left = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_x()
        .expect("horizontal scroll view exposes scroll_x");
    assert!(
        (after_left - 0.0).abs() < 1e-3,
        "scroll_left must return scroll_x to start: {after_left}"
    );
}

#[test]
fn rendered_list_scroll_directions_scroll_by_and_scroll_into_view() {
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(320, 240)
        .mount_offscreen(|| {
            List::for_each(row_items(), |item| {
                hstack((text(row_label(item.into_inner())), spacer()))
            })
        });
    app.settle();

    app.query().role(Role::LIST).scroll_down();
    let after_down = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("rendered list exposes scroll_y");
    assert!(
        after_down > 0.0,
        "rendered scroll_down must move scroll_y: {after_down}"
    );

    app.query().role(Role::LIST).scroll_up();
    let after_up = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("rendered list exposes scroll_y");
    assert!(
        after_up.abs() < 1e-3,
        "rendered scroll_up must return scroll_y to 0: {after_up}"
    );

    app.query()
        .role(Role::LIST)
        .scroll_by(Axis::Vertical, 240.0);
    let after_scroll_by = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("rendered list exposes scroll_y");
    assert!(
        (after_scroll_by - 240.0).abs() < 1.0,
        "scroll_by(Vertical, 240.0) must advance scroll_y by 240pt, got {after_scroll_by}"
    );

    // Row 1 is now scrolled offscreen; scroll back partially so Row 1 straddles
    // the top edge, then use scroll_into_view to reveal it fully.
    let list_handle = app.query().role(Role::LIST).single();
    list_handle.scroll_by(&mut app, Axis::Vertical, -220.0);
    let straddling_y = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("rendered list exposes scroll_y");
    assert!(
        (straddling_y - 20.0).abs() < 1.0,
        "scroll_by(Vertical, -220.0) must scroll back to ~20pt, got {straddling_y}"
    );

    let list_bounds = app.query().role(Role::LIST).single().bounds();
    let row_1_before = app
        .query()
        .role(Role::LIST_ITEM)
        .label("Row 1")
        .single()
        .bounds();
    assert!(
        row_1_before.y() < list_bounds.y(),
        "Row 1 should straddle the top clip before scroll_into_view: row={row_1_before:?} list={list_bounds:?}"
    );

    app.query()
        .role(Role::LIST_ITEM)
        .label("Row 1")
        .scroll_into_view();
    let row_1_after = app
        .query()
        .role(Role::LIST_ITEM)
        .label("Row 1")
        .single()
        .bounds();
    assert!(
        row_1_after.y() >= list_bounds.y() - 0.5,
        "scroll_into_view must bring Row 1 inside the list viewport: row={row_1_after:?} list={list_bounds:?}"
    );
}

#[test]
fn rendered_horizontal_and_bidirectional_scroll_by_and_directions() {
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(300, 200)
        .mount_offscreen(|| {
            ScrollView::new(
                Axis::All,
                hstack((
                    text("Left").size(500.0, 500.0),
                    text("Right").size(500.0, 500.0),
                )),
            )
            .size(300.0, 200.0)
        });
    app.settle();

    app.query()
        .role(Role::SCROLL_VIEW)
        .scroll_by(Axis::Horizontal, 240.0);
    let scroll_x = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_x()
        .expect("scroll_x");
    assert!(
        (scroll_x - 240.0).abs() < 1.0,
        "scroll_by(Horizontal, 240.0) must advance scroll_x to ~240pt, got {scroll_x}"
    );

    app.query().role(Role::SCROLL_VIEW).scroll_right();
    let after_right = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_x()
        .expect("scroll_x");
    assert!(
        after_right > scroll_x,
        "scroll_right must advance scroll_x past {scroll_x}, got {after_right}"
    );

    app.query().role(Role::SCROLL_VIEW).scroll_left();
    let after_left = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_x()
        .expect("scroll_x");
    assert!(
        after_left < after_right,
        "scroll_left must move scroll_x back from {after_right}, got {after_left}"
    );

    app.query()
        .role(Role::SCROLL_VIEW)
        .scroll_by(Axis::Vertical, 120.0);
    let scroll_y = app
        .query()
        .role(Role::SCROLL_VIEW)
        .single()
        .node()
        .scroll_y()
        .expect("scroll_y");
    assert!(
        (scroll_y - 120.0).abs() < 1.0,
        "scroll_by(Vertical, 120.0) must advance scroll_y to ~120pt, got {scroll_y}"
    );
}

#[test]
#[should_panic(expected = "Axis::Horizontal or Axis::Vertical")]
fn scroll_by_rejects_axis_all() {
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(300, 200)
        .mount_offscreen(|| {
            ScrollView::new(Axis::All, text("Wide").size(600.0, 600.0)).size(300.0, 200.0)
        });
    app.query()
        .role(Role::SCROLL_VIEW)
        .scroll_by(Axis::All, 40.0);
}
