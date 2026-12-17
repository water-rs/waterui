//! Coverage for water-rs/waterui#4323: `long_press` and `secondary_click`
//! on queries and element handles resolve their point through
//! `HeadlessRuntime::accessibility_activation_point`, honoring clipping and
//! scroll offsets and failing with a clear not-visible message when the target
//! lies outside the clip.

use std::time::Duration;

use waterui::Binding;
use waterui::Signal as _;
use waterui::ViewExt as _;
use waterui::component::list::List;
use waterui::component::menu::CommandExt as _;
use waterui::component::{hstack, spacer, text, vstack};
use waterui::id::SelfId;
use waterui::layout::scroll::{Axis, ScrollView};
use waterui::reactive::collection::BindingList;
use waterui_testing::{
    AccessibilityActivationPointError, DEFAULT_LONG_PRESS_DURATION, ElementRef, HeadlessRuntime,
    NodeId, OffscreenApp, Role, ui,
};

const ROW_COUNT: i32 = 10;

fn row_items() -> BindingList<SelfId<i32>> {
    BindingList::from((1..=ROW_COUNT).map(SelfId::new).collect::<Vec<_>>())
}

fn row_label(row: i32) -> String {
    format!("Row {row}")
}

fn mount_long_press_list() -> (OffscreenApp, Binding<i32>) {
    let presses = Binding::container(0_i32);
    let counter = presses.clone();
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(360, 240)
        .mount_offscreen(move || {
            let counter = counter.clone();
            List::for_each(row_items(), move |item| {
                let row = item.into_inner();
                let counter = counter.clone();
                hstack((text(row_label(row)), spacer())).on_long_press(move || {
                    counter.with_mut(|c| *c += 1);
                })
            })
        });
    app.settle();
    (app, presses)
}

fn mount_context_menu_list() -> (OffscreenApp, Binding<i32>) {
    let actions = Binding::container(0_i32);
    let counter = actions.clone();
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(360, 240)
        .mount_offscreen(move || {
            let counter = counter.clone();
            List::for_each(row_items(), move |item| {
                let row = item.into_inner();
                let counter = counter.clone();
                hstack((text(row_label(row)), spacer())).context_menu(vec!["Inspect".action(
                    move || {
                        counter.with_mut(|c| *c += 1);
                    },
                )])
            })
        });
    app.settle();
    (app, actions)
}

fn row_one(app: &mut OffscreenApp) -> ElementRef<HeadlessRuntime> {
    app.query()
        .role(Role::LIST_ITEM)
        .label(row_label(1))
        .single()
}

fn clip_top(app: &mut OffscreenApp) -> f32 {
    app.query().role(Role::LIST).single().bounds().y()
}

fn strip_edges(app: &OffscreenApp, row: NodeId) -> (f32, f32) {
    let top = app
        .activation_point(row, 0.5, 0.0)
        .expect("a mounted row's strip resolves a hittable point")
        .1;
    let bottom = app
        .activation_point(row, 0.5, 1.0)
        .expect("a mounted row's strip resolves a hittable point")
        .1;
    (top, bottom)
}

fn scroll_by(app: &mut OffscreenApp, distance: f32) {
    app.scroll_at(180.0, 120.0, 0.0, -distance, false);
    app.pump_for(Duration::from_millis(500));
}

fn assert_row_one_straddles(app: &mut OffscreenApp) {
    let list = app.query().role(Role::LIST).single().bounds();
    let row = row_one(app).bounds();
    assert!(
        row.y() < list.y() && row.y() + row.height() > list.y(),
        "the straddling row reports its full logical bounds: row={row:?} list={list:?}"
    );
}

#[test]
fn long_press_on_partially_straddling_row_honors_threshold_and_fires() {
    let (mut app, presses) = mount_long_press_list();
    let clip = clip_top(&mut app);
    let row = row_one(&mut app);
    let (strip_top, strip_bottom) = strip_edges(&app, row.id());

    scroll_by(&mut app, strip_top.midpoint(strip_bottom) - clip);
    assert_row_one_straddles(&mut app);

    // Shorter than DEFAULT_LONG_PRESS_DURATION does not fire.
    app.query()
        .role(Role::LIST_ITEM)
        .label(row_label(1))
        .long_press(Duration::from_millis(100));
    assert_eq!(presses.snapshot(), 0);

    // Holding for the framework default threshold fires at the visible fragment.
    app.query()
        .role(Role::LIST_ITEM)
        .label(row_label(1))
        .long_press(DEFAULT_LONG_PRESS_DURATION);
    assert_eq!(presses.snapshot(), 1);

    let row = row_one(&mut app);
    row.long_press(&mut app, DEFAULT_LONG_PRESS_DURATION);
    assert_eq!(presses.snapshot(), 2);
}

#[test]
#[should_panic(expected = "is not visible")]
fn long_press_on_fully_clipped_scrolled_element_fails_not_visible() {
    let counter = Binding::container(0_i32);
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(360, 240)
        .mount_offscreen(move || {
            let counter = counter.clone();
            ScrollView::new(
                Axis::Vertical,
                vstack((
                    text("Target")
                        .a11y_id("target")
                        .size(240.0, 60.0)
                        .on_long_press(move || {
                            counter.with_mut(|c| *c += 1);
                        }),
                    text("Filler").size(240.0, 480.0),
                )),
            )
            .size(360.0, 240.0)
        });
    app.settle();

    app.scroll_at(180.0, 120.0, 0.0, -120.0, false);
    let target = app.query().identifier("target").single();
    assert_eq!(
        app.activation_point(target.id(), 0.5, 0.5),
        Err(AccessibilityActivationPointError::EmptyFragment),
    );

    app.query()
        .identifier("target")
        .long_press(DEFAULT_LONG_PRESS_DURATION);
}

#[test]
fn secondary_click_on_partially_straddling_row_opens_context_menu() {
    let (mut app, actions) = mount_context_menu_list();
    let clip = clip_top(&mut app);
    let row = row_one(&mut app);
    let (strip_top, strip_bottom) = strip_edges(&app, row.id());

    scroll_by(&mut app, strip_top.midpoint(strip_bottom) - clip);
    assert_row_one_straddles(&mut app);

    app.query()
        .role(Role::LIST_ITEM)
        .label(row_label(1))
        .secondary_click();
    app.query().label("Inspect").tap();
    assert_eq!(actions.snapshot(), 1);

    let row = row_one(&mut app);
    row.secondary_click(&mut app);
    app.query().label("Inspect").tap();
    assert_eq!(actions.snapshot(), 2);
}

#[test]
#[should_panic(expected = "is not visible")]
fn secondary_click_on_fully_clipped_scrolled_element_fails_not_visible() {
    let counter = Binding::container(0_i32);
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(360, 240)
        .mount_offscreen(move || {
            let counter = counter.clone();
            ScrollView::new(
                Axis::Vertical,
                vstack((
                    text("Target")
                        .a11y_id("target")
                        .size(240.0, 60.0)
                        .context_menu(vec!["Inspect".action(move || {
                            counter.with_mut(|c| *c += 1);
                        })]),
                    text("Filler").size(240.0, 480.0),
                )),
            )
            .size(360.0, 240.0)
        });
    app.settle();

    app.scroll_at(180.0, 120.0, 0.0, -120.0, false);
    let target = app.query().identifier("target").single();
    assert_eq!(
        app.activation_point(target.id(), 0.5, 0.5),
        Err(AccessibilityActivationPointError::EmptyFragment),
    );

    app.query().identifier("target").secondary_click();
}
