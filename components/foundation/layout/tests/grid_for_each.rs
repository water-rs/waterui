//! Virtualization, per-item update, and spacing tests for `Grid::for_each` and static `grid(...)`.

use std::cell::Cell;
use std::rc::Rc;

use nami::collection::BindingList;
use waterui::graphics::color::Srgb;
use waterui::prelude::*;
use waterui_core::id::Identifiable;
use waterui_testing::{NodeBounds, Role, TestStyle, ui};

#[derive(Clone, PartialEq)]
struct GridItem {
    id: u64,
    label: String,
}

impl Identifiable for GridItem {
    type Id = u64;

    fn id(&self) -> Self::Id {
        self.id
    }
}

fn cell_card(label: String, height: f32) -> impl View {
    text(label)
        .foreground(Srgb::WHITE)
        .height(height)
        .background(Srgb::from_hex("#225588"))
}

fn make_items(count: u64) -> BindingList<GridItem> {
    BindingList::from(
        (0..count)
            .map(|id| GridItem {
                id,
                label: format!("cell-{id}"),
            })
            .collect::<Vec<_>>(),
    )
}

#[test]
fn ten_thousand_item_grid_for_each_realizes_only_visible_cells() {
    let builds = Rc::new(Cell::new(0_usize));
    let items = make_items(10_000);
    let controller = ScrollController::new(Point::zero());

    let mut app = ui()
        .viewport(300, 400)
        .theme(TestStyle::new())
        .mount_offscreen({
            let builds = Rc::clone(&builds);
            let controller = controller.clone();
            move || {
                let builds = Rc::clone(&builds);
                scroll(
                    Grid::for_each(3, items.clone(), move |item: GridItem| {
                        builds.set(builds.get() + 1);
                        cell_card(item.label, 50.0)
                    })
                    .horizontal_spacing(6.0)
                    .vertical_spacing(10.0),
                )
                .scroll_controller(&controller)
            }
        });

    let initial_builds = builds.get();
    assert!(
        initial_builds > 0 && initial_builds < 50,
        "10k-item Grid::for_each must realize only visible cells initially (built {initial_builds})"
    );

    // Check 3-column geometry and separate horizontal/vertical spacing on row 0 and row 1.
    let bounds = |app: &mut waterui_testing::OffscreenApp, label: &str| -> NodeBounds {
        app.query().role(Role::LABEL).label(label).single().bounds()
    };
    let c0 = bounds(&mut app, "cell-0");
    let c1 = bounds(&mut app, "cell-1");
    let c2 = bounds(&mut app, "cell-2");
    let c3 = bounds(&mut app, "cell-3");

    let center_x = |b: NodeBounds| b.x() + b.width() / 2.0;
    let center_y = |b: NodeBounds| b.y() + b.height() / 2.0;
    // Column width = (300 - 2 * 6) / 3 = 96; centers are separated by 96 + 6 = 102.
    assert!(
        (center_x(c1) - center_x(c0) - 102.0).abs() <= 1.0,
        "horizontal spacing 6.0 places col 1 102pt from col 0: c0={c0:?} c1={c1:?}"
    );
    assert!(
        (center_x(c2) - center_x(c1) - 102.0).abs() <= 1.0,
        "horizontal spacing 6.0 places col 2 102pt from col 1: c1={c1:?} c2={c2:?}"
    );
    // Row stride = 50 + 10 = 60.
    assert!(
        (center_y(c3) - center_y(c0) - 60.0).abs() <= 1.0,
        "vertical spacing 10.0 places row 1 60pt below row 0: c0={c0:?} c3={c3:?}"
    );

    // Deep jump into the 10k-item grid materializes only the new viewport window.
    controller.scroll_to(Point::new(0.0, 24_000.0));
    app.settle();
    // 24_000 / 60 = row 400 -> item 1200.
    app.query()
        .role(Role::LABEL)
        .label("cell-1200")
        .assert_exists();
    assert!(
        builds.get() < 120,
        "jumping deep into 10k-item grid must not realize off-screen cells (total builds: {})",
        builds.get()
    );
}

#[test]
fn grid_for_each_updates_per_item_on_insert_remove_and_replace() {
    let builds = Rc::new(Cell::new(0_usize));
    let mut items = make_items(10_000);

    let mut app = ui()
        .viewport(300, 350)
        .theme(TestStyle::new())
        .mount_offscreen({
            let items = items.clone();
            let builds = Rc::clone(&builds);
            move || {
                let builds = Rc::clone(&builds);
                scroll(
                    Grid::for_each(3, items.clone(), move |item: GridItem| {
                        builds.set(builds.get() + 1);
                        cell_card(item.label, 50.0)
                    })
                    .horizontal_spacing(4.0)
                    .vertical_spacing(12.0),
                )
            }
        });

    let baseline = builds.get();
    assert!(baseline > 0 && baseline < 50);

    // 1. In-place update on one visible cell rebuilds only that 1 cell.
    items.set(
        2,
        GridItem {
            id: 2,
            label: String::from("updated-2"),
        },
    );
    app.settle();
    assert_eq!(
        builds.get() - baseline,
        1,
        "updating visible cell 2 must rebuild exactly 1 cell"
    );
    app.query()
        .role(Role::LABEL)
        .label("updated-2")
        .assert_exists();

    // 2. Updating an off-screen cell at index 5000 builds 0 cells.
    let before_offscreen = builds.get();
    items.set(
        5000,
        GridItem {
            id: 5000,
            label: String::from("updated-5000"),
        },
    );
    app.settle();
    assert_eq!(
        builds.get(),
        before_offscreen,
        "updating off-screen cell 5000 must build 0 cells"
    );

    // 3. Inserting a cell into the visible area builds only the newly inserted cell
    // (existing visible cells shift position without rebuilding).
    let before_insert = builds.get();
    items.insert(
        1,
        GridItem {
            id: 99_999,
            label: String::from("inserted-99999"),
        },
    );
    app.settle();
    assert_eq!(
        builds.get() - before_insert,
        1,
        "inserting a visible cell must only build the inserted cell"
    );
    app.query()
        .role(Role::LABEL)
        .label("inserted-99999")
        .assert_exists();

    // 4. Removing a visible cell does not rebuild surviving visible cells
    // (at most one newly entering cell at the viewport bottom may build).
    let before_remove = builds.get();
    let removed = items.remove(1);
    assert_eq!(removed.id, 99_999);
    app.settle();
    let remove_delta = builds.get() - before_remove;
    assert!(
        remove_delta <= 1,
        "removing a visible cell must not rebuild existing cells (delta={remove_delta})"
    );
    app.query()
        .role(Role::LABEL)
        .label("inserted-99999")
        .assert_not_exists();
}

#[test]
fn grid_for_each_scroll_controller_scrolls_to_item_by_id() {
    let builds = Rc::new(Cell::new(0_usize));
    let items = make_items(2_000);
    let controller = ScrollController::new(0_u64);

    let mut app = ui()
        .viewport(300, 300)
        .theme(TestStyle::new())
        .mount_offscreen({
            let builds = Rc::clone(&builds);
            let controller = controller.clone();
            move || {
                let builds = Rc::clone(&builds);
                scroll(
                    Grid::for_each(3, items.clone(), move |item: GridItem| {
                        builds.set(builds.get() + 1);
                        cell_card(item.label, 50.0)
                    })
                    .horizontal_spacing(4.0)
                    .vertical_spacing(10.0),
                )
                .scroll_controller(&controller)
            }
        });

    assert!(builds.get() < 40);
    controller.scroll_to(900_u64);
    app.settle();
    app.query()
        .role(Role::LABEL)
        .label("cell-900")
        .assert_exists();
    assert!(
        builds.get() < 100,
        "scrolling to item id 900 must virtualize without building intermediate cells (built {})",
        builds.get()
    );
}

#[test]
fn static_grid_supports_separate_horizontal_and_vertical_spacing() {
    let mut app = ui()
        .viewport(204, 200)
        .theme(TestStyle::new())
        .mount_offscreen(|| {
            let box_view = |label: &'static str| {
                text(label)
                    .foreground(Srgb::WHITE)
                    .size(100.0, 30.0)
                    .background(Srgb::from_hex("#336699"))
            };
            grid(
                2,
                [
                    grid_row((box_view("A1"), box_view("A2"))),
                    grid_row((box_view("B1"), box_view("B2"))),
                ],
            )
            .horizontal_spacing(4.0)
            .vertical_spacing(18.0)
        });

    let bounds = |app: &mut waterui_testing::OffscreenApp, label: &str| {
        app.query().role(Role::LABEL).label(label).single().bounds()
    };
    let a1 = bounds(&mut app, "A1");
    let a2 = bounds(&mut app, "A2");
    let b1 = bounds(&mut app, "B1");

    let center_x = |b: NodeBounds| b.x() + b.width() / 2.0;
    let center_y = |b: NodeBounds| b.y() + b.height() / 2.0;
    assert!(
        (center_x(a2) - center_x(a1) - 104.0).abs() <= 1.0,
        "horizontal spacing 4.0 separates 100pt columns by 104pt: a1={a1:?} a2={a2:?}"
    );
    assert!(
        (center_y(b1) - center_y(a1) - 48.0).abs() <= 1.0,
        "vertical spacing 18.0 separates 30pt rows by 48pt: a1={a1:?} b1={b1:?}"
    );
}
